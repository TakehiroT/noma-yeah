//! The egui window. [`App`] owns both the conversion queue [`Session`] + [`Worker`]
//! and the direct metadata editor [`MetadataSession`] + [`MetadataWorker`].
//! Widgets only read state and return [`Action`]s, which `App::handle` applies
//! at the end of the frame.

mod confirm;
mod convert_inspector;
mod grid;
mod keyboard;
#[cfg(not(nomayeah_shard_skip_matrix))]
#[cfg(test)]
mod matrix_tests;
mod metadata_inspector;
mod metadata_table;
mod metadata_tools;
mod playback_bar;
mod queue;
mod settings;
#[cfg(not(nomayeah_shard_skip_ui_tests))]
#[cfg(test)]
mod tests;
mod theme;
#[cfg(any(
    all(test, not(nomayeah_shard_skip_tier2_harness)),
    feature = "tier2-harness"
))]
#[doc(hidden)]
pub mod tier2_harness;
mod tools;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Duration;

use egui::accesskit::Role;
use egui::{
    pos2, vec2, Align, Align2, Color32, Context, EventFilter, Frame, Id, Key, Layout, Margin,
    Modifiers, Order, Rect, Response, Sense, Stroke, TextureHandle, Ui, UiBuilder, ViewportCommand,
    WidgetInfo,
};

use self::keyboard::Region;
use self::metadata_inspector::{
    picture_patch_from_path, picture_patch_from_png_bytes, InspectorState,
};
use self::metadata_table::{InlineColumn, TableState};
use self::queue::{
    button, icon_button, is_ogg_tags_disabled, menu_item_button, paint_close, ConvertInlineColumn,
    ConvertPrimaryKind, ConvertTableState, NoticeTone, Tone,
};
use self::settings::{checkbox, heading, section_divider, small};
use self::tools::{ToolKind, ToolPreview, ToolsState, Workspace};
use crate::audio::mp3::{Mp3BitrateMode, Mp3CbrKbps, Mp3VbrQuality};
use crate::audio::normalize::NormalizeConfig;
use crate::error::ProcessingError;
use crate::metadata::actions::{diff_to_tag_patch, evaluate_actions, TagAction};
use crate::metadata::artwork::{encode_rgba_to_png, prepare_picture_slot};
use crate::metadata::model::{ImageInput, PictureKind, TagPatch, WavTagPolicy};
use crate::metadata::template::Template;
use crate::pipeline::plan::{validate_artwork_path, validate_output_dir};
use crate::pipeline::{OggQuality, OutputFormatKind, OutputMetadataOptions};
use crate::playback::worker::PlaybackWorker;
use crate::preset::{
    builtin_presets, ConvertFormatName, ConvertPresetPayload, FadeOutSpec, Mp3ModeSpec,
    Mp3OptionsSpec, NormalizeSpec, OggOptionsSpec, Preset, PresetKind, PresetKindFilter,
    PresetPayload, PresetStore,
};
use crate::selection;
use crate::session::metadata::{
    ArtworkAttachMode, MetadataCommand, MetadataEntryId, MetadataInput, MetadataPhase,
    MetadataSession,
};
use crate::session::playback::{
    ActivePlayback, ActivePlaybackContext, PlaybackCommand, PlaybackInput, PlaybackSession,
    PlaybackStatus, PlaybackTrackRequest, SEEK_STEP_COARSE_MS, SEEK_STEP_MS,
};
use crate::session::worker::{MetadataWorker, Worker};
use crate::session::{
    check_rules, inherits_input_tags, Command, EditScope, EntryId, FadeOut, FormatSet, Input,
    Mp3Mode, OutputNameError, Phase, Session, Settings, SilenceMs, TrackRow,
};

const TITLE: &str = "NomaYeah";
const ICON_PNG: &[u8] = include_bytes!("../../assets/icons/128x128.png");
const ICON_ICO: &[u8] = include_bytes!("../../assets/icons/icon.ico");

fn app_icon_image() -> &'static egui::ColorImage {
    static CACHE: OnceLock<egui::ColorImage> = OnceLock::new();
    CACHE.get_or_init(|| {
        let icon = eframe::icon_data::from_png_bytes(ICON_PNG).expect("the bundled icon is a PNG");
        egui::ColorImage::from_rgba_unmultiplied(
            [icon.width as usize, icon.height as usize],
            &icon.rgba,
        )
    })
}

/// Decodes a single square entry of `target_size` from the bundled Windows `.ico`
/// (supporting both PNG and 32-bit bottom-up BGRA BMP DIB payloads in pure safe Rust).
fn decode_ico_entry_color_image(ico_bytes: &[u8], target_size: u32) -> Option<egui::ColorImage> {
    if ico_bytes.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico_bytes[0], ico_bytes[1]]);
    let ico_type = u16::from_le_bytes([ico_bytes[2], ico_bytes[3]]);
    let count = u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]) as usize;
    if reserved != 0 || ico_type != 1 || ico_bytes.len() < 6 + count * 16 {
        return None;
    }
    for idx in 0..count {
        let off = 6 + idx * 16;
        let w = if ico_bytes[off] == 0 {
            256_u32
        } else {
            u32::from(ico_bytes[off])
        };
        let h = if ico_bytes[off + 1] == 0 {
            256_u32
        } else {
            u32::from(ico_bytes[off + 1])
        };
        if w != target_size || h != target_size {
            continue;
        }
        let plen = u32::from_le_bytes([
            ico_bytes[off + 8],
            ico_bytes[off + 9],
            ico_bytes[off + 10],
            ico_bytes[off + 11],
        ]) as usize;
        let poff = u32::from_le_bytes([
            ico_bytes[off + 12],
            ico_bytes[off + 13],
            ico_bytes[off + 14],
            ico_bytes[off + 15],
        ]) as usize;
        let payload = ico_bytes.get(poff..poff.checked_add(plen)?)?;
        if payload.starts_with(b"\x89PNG\r\n\x1a\n") {
            let icon = eframe::icon_data::from_png_bytes(payload).ok()?;
            return Some(egui::ColorImage::from_rgba_unmultiplied(
                [icon.width as usize, icon.height as usize],
                &icon.rgba,
            ));
        }
        if payload.len() < 40 {
            return None;
        }
        let bi_size = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
        let bi_w = i32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
        let bi_h = i32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        let bi_bpp = u16::from_le_bytes([payload[14], payload[15]]);
        if bi_w != w as i32 || bi_h != (h * 2) as i32 || bi_bpp != 32 {
            return None;
        }
        let xor_len = (w as usize) * (h as usize) * 4;
        let xor_slice = payload.get(bi_size..bi_size.checked_add(xor_len)?)?;
        let mut rgba = vec![0_u8; xor_len];
        let row_bytes = (w as usize) * 4;
        for y in 0..(h as usize) {
            let src_row = (h as usize - 1 - y) * row_bytes;
            let dst_row = y * row_bytes;
            for x in 0..(w as usize) {
                let s = src_row + x * 4;
                let d = dst_row + x * 4;
                rgba[d] = xor_slice[s + 2];
                rgba[d + 1] = xor_slice[s + 1];
                rgba[d + 2] = xor_slice[s];
                rgba[d + 3] = xor_slice[s + 3];
            }
        }
        return Some(egui::ColorImage::from_rgba_unmultiplied(
            [w as usize, h as usize],
            &rgba,
        ));
    }
    None
}

struct HeaderIconImages {
    px32: egui::ColorImage,
    px48: egui::ColorImage,
    px64: egui::ColorImage,
    px128: egui::ColorImage,
}

fn header_icon_images() -> &'static HeaderIconImages {
    static CACHE: OnceLock<HeaderIconImages> = OnceLock::new();
    CACHE.get_or_init(|| HeaderIconImages {
        px32: decode_ico_entry_color_image(ICON_ICO, 32)
            .expect("the bundled icon.ico includes a 32x32 entry"),
        px48: decode_ico_entry_color_image(ICON_ICO, 48)
            .expect("the bundled icon.ico includes a 48x48 entry"),
        px64: decode_ico_entry_color_image(ICON_ICO, 64)
            .expect("the bundled icon.ico includes a 64x64 entry"),
        px128: app_icon_image().clone(),
    })
}

/// Multi-resolution header brand icon textures drawn directly from the SVG-rendered ICO tiers
/// so 100% (32 px), 150% (48 px), and 200% (64 px) render 1:1 pixel-sharp without 4:1 bilinear aliasing.
struct HeaderIcons {
    px32: TextureHandle,
    px48: TextureHandle,
    px64: TextureHandle,
    px128: TextureHandle,
}

impl HeaderIcons {
    fn load(ctx: &Context) -> Self {
        let opts = egui::TextureOptions {
            mipmap_mode: Some(egui::TextureFilter::Linear),
            ..egui::TextureOptions::LINEAR
        };
        let images = header_icon_images();
        Self {
            px32: ctx.load_texture("app-icon-32", images.px32.clone(), opts),
            px48: ctx.load_texture("app-icon-48", images.px48.clone(), opts),
            px64: ctx.load_texture("app-icon-64", images.px64.clone(), opts),
            px128: ctx.load_texture("app-icon-128", images.px128.clone(), opts),
        }
    }

    fn for_scale(&self, pixels_per_point: f32) -> &TextureHandle {
        let phys = (32.0 * pixels_per_point).round() as u32;
        if phys <= 32 {
            &self.px32
        } else if phys <= 48 {
            &self.px48
        } else if phys <= 64 {
            &self.px64
        } else {
            &self.px128
        }
    }
}
const RESPONSIVE_INSPECTOR_BREAKPOINT: f32 = 900.0;
const SETTINGS_PANEL_WIDE_BREAKPOINT: f32 = 960.0;
const SETTINGS_PANEL_WIDTH: f32 = 344.0;
const SETTINGS_PANEL_COMPACT_WIDTH: f32 = 320.0;
const INSPECTOR_WIDTH: f32 = 320.0;
/// A narrow window's inspector overlay needs this much height below the strip; with
/// less it starts under the header instead, so a tool panel shows its candidates
/// and 「適用」 at 720 × 560 (§4.6).
const NARROW_OVERLAY_MIN_HEIGHT: f32 = 400.0;
/// The header shows the app name beside the icon from this width up.
const HEADER_TITLE_MIN_WIDTH: f32 = 560.0;
/// The header's preset list grows with its names up to this width, and stays inside a
/// narrower window (`theme::popup_room`).
const PRESET_LIST_MAX_W: f32 = 480.0;

/// Active top-level workspace tab (§4.1, §10 #2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AppMode {
    #[default]
    Convert,
    Metadata,
}

impl AppMode {
    const ALL: [(Self, &'static str); 2] = [(Self::Convert, "変換"), (Self::Metadata, "タグ編集")];
}

/// Convert workspace layout sub-mode (v2 §2.1, §7.3).
/// Defaults to `ConvertFocus` (Left conversion settings panel + Right conversion-only track sheet).
/// `TagAdjust` expands on demand via `タグも整える` to expose tag columns, tools, and inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub(super) enum ConvertViewMode {
    #[default]
    ConvertFocus,
    TagAdjust,
}

/// Destination for a picked or clipboard-pasted cover artwork image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ArtworkPickerTarget {
    MetadataSelected(ArtworkAttachMode),
    ConvertBatch,
    ConvertTracks(Vec<EntryId>),
}

/// Background-loaded preview metadata & bytes for an attached Convert artwork path.
#[derive(Debug, Clone)]
pub(super) struct ArtworkPreviewInfo {
    pub bytes: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub mime_type: String,
    pub byte_len: usize,
    pub sha256: String,
}

pub(super) type ArtworkPreviewCache = HashMap<PathBuf, ArtworkPreviewInfo>;

pub struct App {
    session: Session,
    worker: Worker,
    settings: Settings,
    metadata: MetadataSession,
    metadata_worker: MetadataWorker,
    playback: PlaybackSession,
    playback_worker: PlaybackWorker,
    last_playback_normalize: Option<NormalizeConfig>,
    presets: Vec<Preset>,
    view: ViewState,
}

/// Per-revision cache of derived Tag Edit workspace data so steady frames avoid
/// re-filtering, re-sorting, and re-scanning all loaded tracks (B9).
#[derive(Clone)]
struct MetadataViewCache {
    revision: u64,
    visible_computed: bool,
    visible: Vec<usize>,
    totals: metadata_tools::ChangeTotals,
    wav_count: usize,
}

/// A Convert-workspace top notice paired with its semantic tone so failures (`Danger`)
/// and cautions (`Warning`) always match the row and footer semantics (1 event = 1 color).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConvertNotice {
    tone: NoticeTone,
    message: String,
}

impl ConvertNotice {
    fn warning(message: impl Into<String>) -> Self {
        Self {
            tone: NoticeTone::Warning,
            message: message.into(),
        }
    }

    fn danger(message: impl Into<String>) -> Self {
        Self {
            tone: NoticeTone::Danger,
            message: message.into(),
        }
    }

    fn as_pair(&self) -> (NoticeTone, &str) {
        (self.tone, self.message.as_str())
    }
}

/// Window state that is not part of either domain session.
struct ViewState {
    mode: AppMode,
    convert_mode: ConvertViewMode,
    prefs: theme::UiPreferences,
    prefs_path: PathBuf,
    /// Shows the Detail Settings panel in the right-hand drawer (§2.4, §4.9).
    advanced_open: bool,
    /// Used below 900 px width in `ConvertFocus` to open the full conversion settings drawer (§2.1).
    convert_narrow_settings_open: bool,
    /// Used in `ConvertFocus` to show the read-only conversion detail drawer when clicking a done row (§2.7).
    convert_detail_open: bool,
    /// Used below 900 px width in `TagAdjust` to open the Convert tag inspector overlay (§4.2).
    convert_narrow_inspector_open: bool,
    /// Used below 900 px width to toggle the Tag Edit inspector drawer (§4.2).
    metadata_inspector_open: bool,
    /// The key list (F1) is open.
    keys_open: bool,
    /// Where the header ends, for an overlay that covers the strip on a short window.
    header_bottom: f32,
    /// The zoom egui had last frame, to tell Ctrl+＋ / − / 0 from a menu choice.
    zoom_seen: f32,
    preset_modal_open: bool,
    preset_save_name: String,
    preset_save_desc: String,
    preset_notice: Option<String>,
    /// Persistent dismissible notice for rejected drops (A13, G11) and Convert alerts.
    convert_notice: Option<ConvertNotice>,
    /// Immediate inline feedback shown after clicking the sole selected output format.
    format_guard_hint: bool,
    inspector: InspectorState,
    convert_table: ConvertTableState,
    table: TableState,
    tools: ToolsState,
    /// The Convert workspace keeps its own tool forms and open tool (§4.6).
    convert_tools: ToolsState,
    /// The open Convert tool's preview and what it was worked out from.
    convert_preview: Option<((u64, String), ToolPreview<EntryId>)>,
    /// The open Tag Edit tool's preview and what it was worked out from.
    metadata_preview: Option<((u64, String), ToolPreview<MetadataEntryId>)>,
    /// Cached Tag Edit visible order and dirty/WAV counters keyed by `metadata.revision()`.
    metadata_cache: Option<MetadataViewCache>,
    confirm: confirm::ConfirmViewState,
    artwork_previews: ArtworkPreviewCache,
    /// A close arrived while busy; the window closes itself once both workers are idle.
    close_pending: bool,
    /// Deferred persistence for `prefs.playback_volume` so slider drags write once on release.
    playback_volume_dirty: bool,
    open_folder_error: Option<String>,
    picking: bool,
    notices: (Sender<Notice>, Receiver<Notice>),
    icons: HeaderIcons,
}

/// Results that helper threads hand back to the UI thread.
enum Notice {
    PickedConvert(Vec<PathBuf>),
    PickedOutputDir(Option<PathBuf>),
    PickedMetadataFiles(Vec<PathBuf>),
    PickedMetadataFolder(Option<PathBuf>),
    PickedArtwork {
        target: ArtworkPickerTarget,
        path: Option<PathBuf>,
    },
    ClipboardArtwork {
        target: ArtworkPickerTarget,
        result: Result<Vec<u8>, String>,
    },
    ConvertArtworkPreview {
        path: PathBuf,
        info: ArtworkPreviewInfo,
    },
    RevealFailed(String),
}

/// What a widget asks for; applied once the frame is laid out.
pub(super) enum Action {
    Pick,
    PickOutputDir,
    SetOutputDir(Option<PathBuf>),
    Reveal(PathBuf),
    Session(Command),
    SwitchMode(AppMode),
    SetConvertMode(ConvertViewMode),
    OpenConvertDetail,
    ApplyQuickPurpose(settings::QuickPurpose),
    SendPathsToMetadata(Vec<PathBuf>),
    SendMetadataToConvert,
    PickMetadataFiles,
    PickMetadataFolder,
    PickArtworkFile { target: ArtworkPickerTarget },
    PasteClipboardArtwork { target: ArtworkPickerTarget },
    Metadata(MetadataCommand),
    Playback(PlaybackCommand),
    ApplyPreset(Box<Preset>),
    OpenPresetModal,
    SaveCurrentConvertPreset { name: String, description: String },
    DeleteUserPreset(String),
    SetThemeMode(theme::ThemeMode),
    SetZoom(f32),
    SetReduceMotion(bool),
    OpenKeys,
    DismissConvertNotice,
    DismissPresetNotice,
}

/// The conversion session phase as the controls see it. Every disabled or
/// visible condition in Convert mode is derived from this, nowhere else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Run {
    Idle,
    Planning,
    Ready,
    Running,
    Stopping,
}

impl Run {
    fn of(phase: &Phase) -> Self {
        match phase {
            Phase::Idle => Self::Idle,
            Phase::Ready(_) => Self::Ready,
            Phase::Planning {
                stop_requested: false,
                ..
            } => Self::Planning,
            Phase::Running {
                stop_requested: false,
                ..
            } => Self::Running,
            Phase::Planning { .. } | Phase::Running { .. } => Self::Stopping,
        }
    }

    /// Settings, the drop zone, Clear and Remove only act on an idle queue.
    pub(super) fn locked(self) -> bool {
        self != Self::Idle
    }

    /// Work is in flight, so closing the window has to wait for it.
    fn busy(self) -> bool {
        matches!(self, Self::Planning | Self::Running | Self::Stopping)
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::new_with_prefs_path(cc, theme::default_ui_prefs_path())
    }

    pub(crate) fn new_with_prefs_path(
        cc: &eframe::CreationContext<'_>,
        prefs_path: PathBuf,
    ) -> Self {
        let repaint_playback = cc.egui_ctx.clone();
        let playback_worker = PlaybackWorker::spawn(move || repaint_playback.request_repaint());
        Self::new_with_prefs_and_playback(cc, prefs_path, playback_worker)
    }

    fn new_with_prefs_and_playback(
        cc: &eframe::CreationContext<'_>,
        prefs_path: PathBuf,
        playback_worker: PlaybackWorker,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        let prefs = theme::load_ui_preferences_from(&prefs_path);
        let zoom_seen = prefs.zoom_factor;
        let initial_volume = prefs.playback_volume;
        theme::install(&ctx, &prefs);
        let icons = HeaderIcons::load(&ctx);
        let repaint_convert = ctx.clone();
        let repaint_metadata = ctx.clone();
        let presets = PresetStore::open_default()
            .list(PresetKindFilter::All)
            .unwrap_or_else(|_| builtin_presets());
        let settings = Settings::default();
        let last_playback_normalize = settings.normalize_config();
        Self {
            session: Session::default(),
            worker: Worker::spawn(move || repaint_convert.request_repaint()),
            settings,
            metadata: MetadataSession::default(),
            metadata_worker: MetadataWorker::spawn(move || repaint_metadata.request_repaint()),
            playback: PlaybackSession::new(initial_volume),
            playback_worker,
            last_playback_normalize,
            presets,
            view: ViewState {
                mode: AppMode::Convert,
                convert_mode: ConvertViewMode::ConvertFocus,
                prefs,
                prefs_path,
                advanced_open: false,
                convert_narrow_settings_open: false,
                convert_detail_open: false,
                convert_narrow_inspector_open: false,
                metadata_inspector_open: false,
                preset_modal_open: false,
                keys_open: false,
                header_bottom: 0.0,
                zoom_seen,
                preset_save_name: String::new(),
                preset_save_desc: String::new(),
                preset_notice: None,
                convert_notice: None,
                format_guard_hint: false,
                inspector: InspectorState::default(),
                convert_table: ConvertTableState::default(),
                table: TableState::default(),
                tools: ToolsState::default(),
                convert_tools: ToolsState::default(),
                convert_preview: None,
                metadata_preview: None,
                metadata_cache: None,
                confirm: confirm::ConfirmViewState::default(),
                artwork_previews: HashMap::new(),
                close_pending: false,
                playback_volume_dirty: false,
                open_folder_error: None,
                picking: false,
                notices: mpsc::channel(),
                icons,
            },
        }
    }

    fn run(&self) -> Run {
        Run::of(&self.session.phase)
    }

    fn apply_playback(&mut self, input: impl Into<PlaybackInput>) {
        let effects = self.playback.apply(input.into());
        for effect in effects {
            self.playback_worker.execute(effect);
        }
        if (self.view.prefs.playback_volume - self.playback.volume).abs() > 0.001 {
            self.view.prefs.playback_volume = self.playback.volume;
            self.view.playback_volume_dirty = true;
        }
    }

    fn sync_playback_normalize_settings(&mut self) {
        let next = self.settings.normalize_config();
        if !normalize_configs_eq(self.last_playback_normalize, next) {
            self.last_playback_normalize = next;
            self.apply_playback(PlaybackCommand::UpdateNormalizeSettings(next));
        }
    }

    fn flush_playback_volume_preference(&mut self, ctx: &Context) {
        if self.view.playback_volume_dirty && !ctx.input(|i| i.pointer.any_down()) {
            self.view.playback_volume_dirty = false;
            let _ = theme::save_ui_preferences_to(&self.view.prefs_path, &self.view.prefs);
        }
    }

    fn apply(&mut self, input: impl Into<Input>) {
        let was_running = matches!(self.session.phase, Phase::Running { .. });
        let effects = self.session.apply(input);
        // Gate A25 / design §2.5: synchronous handle-release barrier on EVERY transition
        // into Phase::Running BEFORE dispatching conversion worker jobs (even if an async
        // Stop was dispatched moments earlier).
        if !was_running && matches!(self.session.phase, Phase::Running { .. }) {
            self.apply_playback(PlaybackCommand::StopForWrite);
        }
        for effect in effects {
            self.worker.execute(effect);
        }
        // Returning to ConvertFocus once conversion runs ensures the read-only running
        // settings card (SC-12) and zero-click completion silence comparison (SC-13, AC11)
        // are always shown even when conversion started from TagAdjust.
        if matches!(self.session.phase, Phase::Running { .. })
            && self.view.convert_mode == ConvertViewMode::TagAdjust
        {
            self.view.convert_mode = ConvertViewMode::ConvertFocus;
            self.view.convert_table.cancel_inline_edit();
            self.view.convert_tools.active_tool = None;
            self.view.convert_narrow_inspector_open = false;
        }
    }

    fn apply_metadata(&mut self, input: impl Into<MetadataInput>) {
        let input = input.into();
        let was_writing = matches!(
            self.metadata.phase,
            MetadataPhase::Saving { .. } | MetadataPhase::Undoing { .. }
        );
        let (is_clear, removed_ids) = match &input {
            MetadataInput::Command(MetadataCommand::ClearAll) => (true, Vec::new()),
            MetadataInput::Command(MetadataCommand::RemoveEntry(id)) => (false, vec![*id]),
            MetadataInput::Command(MetadataCommand::RemoveSelected) => {
                (false, self.metadata.selection.iter().collect())
            }
            _ => (false, Vec::new()),
        };
        let effects = self.metadata.apply(input);
        // Gate A25 / design §2.5: synchronous handle-release barrier on EVERY transition
        // into Saving or Undoing BEFORE dispatching metadata worker write/undo effects.
        let now_writing = matches!(
            self.metadata.phase,
            MetadataPhase::Saving { .. } | MetadataPhase::Undoing { .. }
        );
        if !was_writing && now_writing {
            self.apply_playback(PlaybackCommand::StopForWrite);
        } else if is_clear {
            self.apply_playback(PlaybackCommand::OnWorkspaceReset);
        } else if !removed_ids.is_empty() {
            self.apply_playback(PlaybackCommand::OnMetadataTracksRemoved(removed_ids));
        }
        for effect in effects {
            self.metadata_worker.execute(effect);
        }
    }

    /// The dialog and a drop in Convert mode both end here, sharing one validation path.
    fn add(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() || self.run().locked() {
            return;
        }
        let selection = selection::resolve(paths);
        self.apply(Command::Add(selection.items, selection.issues));
    }

    fn current_convert_artwork_target(&self) -> ArtworkPickerTarget {
        if self.session.selection.is_empty() {
            ArtworkPickerTarget::ConvertBatch
        } else {
            let rows = self.session.track_rows(&self.settings);
            let editable: Vec<EntryId> = rows
                .iter()
                .filter(|r| self.session.selection.contains(r.id) && r.editable)
                .map(|r| r.id)
                .collect();
            if editable.is_empty() {
                ArtworkPickerTarget::ConvertBatch
            } else {
                ArtworkPickerTarget::ConvertTracks(editable)
            }
        }
    }

    fn handle_dropped_files(&mut self, dropped: Vec<PathBuf>, ctx: &Context) {
        if dropped.is_empty() {
            return;
        }
        match self.view.mode {
            AppMode::Convert => {
                // Quality gate A13 / G11: never silently discard drops while locked.
                match self.run() {
                    Run::Running | Run::Stopping => {
                        self.view.convert_notice = Some(ConvertNotice::warning(
                            "変換を実行中のため、ファイルを追加できません。完了後または停止後に追加してください。",
                        ));
                        return;
                    }
                    Run::Planning | Run::Ready => {
                        self.view.convert_notice = Some(ConvertNotice::warning(
                            "出力内容の確認中はファイルを追加できません。「設定に戻る」で準備に戻ってから追加してください。",
                        ));
                        return;
                    }
                    Run::Idle => {}
                }
                // If only cover artwork images are dropped while tracks exist, attach cover artwork.
                if !self.session.files.is_empty()
                    && !is_ogg_tags_disabled(&self.settings)
                    && dropped.iter().all(|p| selection::is_artwork_path(p))
                {
                    if let Some(first) = dropped.into_iter().next() {
                        let target = self.current_convert_artwork_target();
                        self.apply_artwork_path(target, first, ctx);
                    }
                    return;
                }
                self.view.convert_notice = None;
                self.add(&dropped);
            }
            AppMode::Metadata => {
                if self.metadata.is_busy() {
                    return;
                }
                let (images, audio_or_dirs): (Vec<PathBuf>, Vec<PathBuf>) = dropped
                    .into_iter()
                    .partition(|p| selection::is_artwork_path(p));
                if !images.is_empty() && !self.metadata.selection.is_empty() {
                    if let Some(first_image) = images.into_iter().next() {
                        self.apply_artwork_path(
                            ArtworkPickerTarget::MetadataSelected(ArtworkAttachMode::ReplaceFront),
                            first_image,
                            ctx,
                        );
                    }
                }
                if !audio_or_dirs.is_empty() {
                    let recursive = self.metadata.edit_settings.scan_recursive;
                    self.apply_metadata(MetadataCommand::ScanPaths {
                        paths: audio_or_dirs,
                        recursive,
                    });
                }
            }
        }
    }

    fn receive(&mut self, ctx: &Context) {
        while let Some(event) = self.worker.try_recv() {
            self.apply(event);
        }
        if let Some(err) = self.session.take_last_plan_error() {
            if let Phase::Ready(plan) = &self.session.phase {
                self.settings.output_dir = plan.settings.output_dir.clone();
                self.view.convert_notice = Some(ConvertNotice::danger(format!(
                    "出力先フォルダーを変更できませんでした。{}",
                    err.reason_ja()
                )));
            } else {
                let out_dir = self
                    .session
                    .last_run_settings
                    .as_ref()
                    .and_then(|s| s.output_dir.as_deref())
                    .or(self.settings.output_dir.as_deref());
                let msg = if crate::session::is_output_dir_plan_error(out_dir, &err) {
                    if err.code == "output_dir_not_writable" {
                        format!(
                            "変換を開始できませんでした。{}出力先を変更するか「入力と同じに戻す」で直して再変換できます。",
                            err.reason_ja()
                        )
                    } else {
                        "変換を開始できませんでした。出力先フォルダーを使えません。出力先を変更するか「入力と同じに戻す」で直して再変換できます。"
                            .to_owned()
                    }
                } else {
                    format!("変換を開始できませんでした。{}", err.reason_ja())
                };
                self.view.convert_notice = Some(ConvertNotice::danger(msg));
            }
        }
        while let Some(event) = self.metadata_worker.try_recv() {
            self.apply_metadata(event);
        }
        while let Some(event) = self.playback_worker.try_recv() {
            self.apply_playback(event);
        }
        if let Some((token, frame)) = self.playback_worker.live_position() {
            self.playback.sync_live_position(token, frame);
        }
        // Gate A24 / H12: periodic repaint runs ONLY while actively playing.
        if self.playback.needs_periodic_repaint() {
            let interval = if self.view.prefs.reduce_motion {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(33)
            };
            ctx.request_repaint_after(interval);
        }
        self.flush_playback_volume_preference(ctx);
        while let Ok(notice) = self.view.notices.1.try_recv() {
            match notice {
                Notice::PickedConvert(paths) => {
                    self.view.picking = false;
                    self.add(&paths);
                }
                Notice::PickedOutputDir(folder) => {
                    self.view.picking = false;
                    if let Some(dir) = folder {
                        self.apply_output_dir(Some(dir));
                    }
                }
                Notice::PickedMetadataFiles(paths) => {
                    self.view.picking = false;
                    if !paths.is_empty() {
                        let recursive = self.metadata.edit_settings.scan_recursive;
                        self.apply_metadata(MetadataCommand::ScanPaths { paths, recursive });
                    }
                }
                Notice::PickedMetadataFolder(folder) => {
                    self.view.picking = false;
                    if let Some(dir) = folder {
                        let recursive = self.metadata.edit_settings.scan_recursive;
                        self.apply_metadata(MetadataCommand::ScanPaths {
                            paths: vec![dir],
                            recursive,
                        });
                    }
                }
                Notice::PickedArtwork { target, path } => {
                    self.view.picking = false;
                    if let Some(path) = path {
                        self.apply_artwork_path(target, path, ctx);
                    }
                }
                Notice::ClipboardArtwork { target, result } => match result {
                    Ok(png_bytes) => self.apply_artwork_png_bytes(target, png_bytes),
                    Err(detail) => match target {
                        ArtworkPickerTarget::MetadataSelected(_) => {
                            self.metadata.last_error = Some(detail);
                        }
                        ArtworkPickerTarget::ConvertBatch
                        | ArtworkPickerTarget::ConvertTracks(_) => {
                            self.view.convert_notice = Some(ConvertNotice::danger(detail));
                        }
                    },
                },
                Notice::ConvertArtworkPreview { path, info } => {
                    self.view.artwork_previews.insert(path, info);
                }
                // Said where it was asked: Tag Edit's notice band or Convert's bar (§6.5).
                Notice::RevealFailed(detail) => match self.view.mode {
                    AppMode::Metadata => self.metadata.last_error = Some(detail),
                    AppMode::Convert => self.view.open_folder_error = Some(detail),
                },
            }
        }
    }

    fn spawn_artwork_preview(&self, path: PathBuf, ctx: &Context) {
        if self.view.artwork_previews.contains_key(&path) {
            return;
        }
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let loaded = validate_artwork_path(&path).and_then(|()| {
                prepare_picture_slot(
                    PictureKind::CoverFront,
                    String::new(),
                    &ImageInput::Path { path: path.clone() },
                    None,
                    false,
                )
            });
            if let Ok((slot, _)) = loaded {
                if let Some(bytes) = slot.raw_bytes {
                    let info = ArtworkPreviewInfo {
                        bytes,
                        width: slot.width,
                        height: slot.height,
                        mime_type: slot.mime_type,
                        byte_len: slot.byte_len,
                        sha256: slot.sha256,
                    };
                    let _ = notices.send(Notice::ConvertArtworkPreview { path, info });
                    ctx.request_repaint();
                }
            }
        });
    }

    fn apply_artwork_path(&mut self, target: ArtworkPickerTarget, path: PathBuf, ctx: &Context) {
        match target {
            ArtworkPickerTarget::MetadataSelected(mode) => {
                let targets: Vec<_> = self.metadata.selection.iter().collect();
                let strip_c2pa = self.metadata.edit_settings.write.strip_c2pa;
                self.apply_metadata(MetadataCommand::RequestAttachArtwork {
                    targets,
                    mode,
                    input: ImageInput::Path { path },
                    optimize: None,
                    strip_c2pa,
                });
            }
            ArtworkPickerTarget::ConvertBatch => {
                if self.run().locked() {
                    return;
                }
                self.spawn_artwork_preview(path.clone(), ctx);
                let patch = TagPatch {
                    pictures: picture_patch_from_path(path),
                    ..TagPatch::default()
                };
                self.apply(Command::ApplyMetadataEdit {
                    scope: EditScope::Batch,
                    patch: Box::new(patch),
                });
            }
            ArtworkPickerTarget::ConvertTracks(ids) => {
                if self.run().locked() {
                    return;
                }
                self.spawn_artwork_preview(path.clone(), ctx);
                let patch = TagPatch {
                    pictures: picture_patch_from_path(path),
                    ..TagPatch::default()
                };
                self.apply(Command::ApplyMetadataEdit {
                    scope: EditScope::Tracks(ids),
                    patch: Box::new(patch),
                });
            }
        }
    }

    pub(crate) fn apply_artwork_png_bytes(
        &mut self,
        target: ArtworkPickerTarget,
        png_bytes: Vec<u8>,
    ) {
        match target {
            ArtworkPickerTarget::MetadataSelected(mode) => {
                let targets: Vec<_> = self.metadata.selection.iter().collect();
                let strip_c2pa = self.metadata.edit_settings.write.strip_c2pa;
                self.apply_metadata(MetadataCommand::RequestAttachArtwork {
                    targets,
                    mode,
                    input: ImageInput::Bytes {
                        bytes: png_bytes,
                        mime_type: Some("image/png".to_owned()),
                    },
                    optimize: None,
                    strip_c2pa,
                });
            }
            ArtworkPickerTarget::ConvertBatch => {
                if self.run().locked() {
                    return;
                }
                let patch = TagPatch {
                    pictures: picture_patch_from_png_bytes(png_bytes),
                    ..TagPatch::default()
                };
                self.apply(Command::ApplyMetadataEdit {
                    scope: EditScope::Batch,
                    patch: Box::new(patch),
                });
            }
            ArtworkPickerTarget::ConvertTracks(ids) => {
                if self.run().locked() {
                    return;
                }
                let patch = TagPatch {
                    pictures: picture_patch_from_png_bytes(png_bytes),
                    ..TagPatch::default()
                };
                self.apply(Command::ApplyMetadataEdit {
                    scope: EditScope::Tracks(ids),
                    patch: Box::new(patch),
                });
            }
        }
    }

    /// #116: closing while busy stops after the current file, then closes.
    /// Playback streams are dropped immediately (< 50 ms) without blocking shutdown (design §2.5).
    fn guard_close(&mut self, ctx: &Context) {
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested {
            if self.view.playback_volume_dirty {
                self.view.playback_volume_dirty = false;
                let _ = theme::save_ui_preferences_to(&self.view.prefs_path, &self.view.prefs);
            }
            if self.playback.active.is_some() || self.playback.status != PlaybackStatus::Stopped {
                self.apply_playback(PlaybackCommand::StopForWrite);
            }
        }
        let convert_busy = self.run().busy();
        let metadata_busy = self.metadata.is_busy();
        let busy = convert_busy || metadata_busy;
        if busy && close_requested {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if !self.view.close_pending {
                self.view.close_pending = true;
                if convert_busy {
                    self.apply(Command::Stop);
                }
                if metadata_busy {
                    self.apply_metadata(MetadataCommand::StopSave);
                }
            }
        }
        if self.view.close_pending && !busy {
            self.view.close_pending = false;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    fn handle_shortcuts(&mut self, ctx: &Context, actions: &mut Vec<Action>) {
        // The key list takes every key while it is open: F1 or Esc closes it (§6.3).
        if self.view.keys_open {
            if ctx.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::F1)
                    || i.consume_key(Modifiers::NONE, Key::Escape)
            }) {
                self.view.keys_open = false;
            }
            return;
        }
        if !self.view.preset_modal_open {
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1)) {
                self.view.keys_open = true;
                return;
            }
            // `consume_key` ignores an unrequested Shift, so Shift+F6 goes first.
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::F6)) {
                keyboard::cycle(ctx, true);
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F6)) {
                keyboard::cycle(ctx, false);
            }
        }
        // In Tag Edit confirmation view (SM-12), Esc cancels and Ctrl+Enter confirms save (§4.7, §6.3).
        // While the playback dock is visible and focus is outside text fields, all simple playback
        // shortcuts (Ctrl+Space/P, J/L, Shift+J/L, M) stay responsive (design §2.3, §4.1).
        if self.view.mode == AppMode::Metadata {
            if let MetadataPhase::PreviewingSave(plan) = &self.metadata.phase {
                if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
                    actions.push(Action::Metadata(MetadataCommand::CancelSavePreview));
                } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter))
                    && plan.affected_count > 0
                {
                    actions.push(Action::Metadata(MetadataCommand::ConfirmSave));
                } else if self.playback.is_dock_visible() && !ctx.text_edit_focused() {
                    if ctx.input_mut(|i| {
                        i.consume_key(Modifiers::COMMAND, Key::Space)
                            || i.consume_key(Modifiers::NONE, Key::P)
                    }) {
                        actions.push(Action::Playback(PlaybackCommand::TogglePlayPause));
                    }
                    if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::J)) {
                        actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                            -SEEK_STEP_COARSE_MS,
                        )));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::L)) {
                        actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                            SEEK_STEP_COARSE_MS,
                        )));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::J)) {
                        actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                            -SEEK_STEP_MS,
                        )));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::L)) {
                        actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                            SEEK_STEP_MS,
                        )));
                    }
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::M)) {
                        actions.push(Action::Playback(PlaybackCommand::ToggleMute));
                    }
                }
                return;
            }
        }
        if self.view.preset_modal_open {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.view.preset_modal_open = false;
            }
            return;
        }

        // Only a text field keeps the keys; a focused cell or button leaves them to the shortcuts (§6.3).
        let typing = ctx.text_edit_focused();

        if ctx.input(|i| i.key_pressed(Key::Escape)) && !typing {
            if self.view.convert_table.inline_edit.is_some() {
                self.view.convert_table.cancel_inline_edit();
            } else if self.view.table.inline_edit.is_some() {
                self.view.table.cancel_inline_edit();
            } else if self.view.mode == AppMode::Convert
                && self.view.convert_tools.active_tool.is_some()
            {
                self.view.convert_tools.active_tool = None;
            } else if self.view.mode == AppMode::Convert && self.view.advanced_open {
                self.view.advanced_open = false;
            } else if self.view.mode == AppMode::Convert && self.view.convert_detail_open {
                self.view.convert_detail_open = false;
            } else if self.view.mode == AppMode::Convert && self.view.convert_narrow_settings_open {
                self.view.convert_narrow_settings_open = false;
            } else if self.view.mode == AppMode::Convert && self.view.convert_narrow_inspector_open
            {
                self.view.convert_narrow_inspector_open = false;
            } else if self.view.mode == AppMode::Convert && self.run() == Run::Ready {
                actions.push(Action::Session(Command::CancelPlan));
            } else if self.view.mode == AppMode::Convert && !self.session.selection.is_empty() {
                actions.push(Action::Session(Command::ClearSelection));
            } else if self.view.mode == AppMode::Metadata && self.view.tools.active_tool.is_some() {
                self.view.tools.active_tool = None;
            } else if self.view.mode == AppMode::Metadata && self.view.tools.history_open {
                self.view.tools.history_open = false;
            } else if self.view.mode == AppMode::Metadata && self.view.metadata_inspector_open {
                self.view.metadata_inspector_open = false;
            } else if self.view.mode == AppMode::Metadata && !self.metadata.selection.is_empty() {
                actions.push(Action::Metadata(MetadataCommand::ClearSelection));
            } else if self.playback.is_dock_visible() {
                // Trailing Esc priority (design §4.1): stop playback & close dock only after
                // inline edit / drawers / confirmation / selection have already been dismissed.
                actions.push(Action::Playback(PlaybackCommand::Stop));
            }
        }

        // Playback dock shortcuts when not typing in a text field (design §4.1).
        if !typing && self.playback.is_dock_visible() {
            if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::J)) {
                actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                    -SEEK_STEP_COARSE_MS,
                )));
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::L)) {
                actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                    SEEK_STEP_COARSE_MS,
                )));
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::J)) {
                actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                    -SEEK_STEP_MS,
                )));
            } else if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::L)) {
                actions.push(Action::Playback(PlaybackCommand::SeekRelativeMs(
                    SEEK_STEP_MS,
                )));
            }
            if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::M)) {
                actions.push(Action::Playback(PlaybackCommand::ToggleMute));
            }
            if self
                .playback
                .active
                .as_ref()
                .is_some_and(ActivePlayback::supports_ab_and_jumps)
            {
                if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::B)) {
                    actions.push(Action::Playback(PlaybackCommand::ToggleBeforeAfter));
                }
                if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::OpenBracket)) {
                    actions.push(Action::Playback(PlaybackCommand::JumpHead));
                }
                if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::CloseBracket)) {
                    actions.push(Action::Playback(PlaybackCommand::JumpTail));
                }
            }
        }

        let cmd_o = ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O));
        let cmd_shift_o =
            ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::O));
        if cmd_shift_o && self.view.mode == AppMode::Metadata && !self.metadata.is_busy() {
            actions.push(Action::PickMetadataFolder);
        } else if cmd_o {
            match self.view.mode {
                AppMode::Convert if !self.run().locked() => actions.push(Action::Pick),
                AppMode::Metadata if !self.metadata.is_busy() => {
                    actions.push(Action::PickMetadataFiles);
                }
                _ => {}
            }
        }

        match self.view.mode {
            AppMode::Convert => {
                // Ctrl+Enter triggers the single primary action (§6.3); blocked while a batch tool is open (AC10).
                let convert_tool_open = self.view.convert_mode == ConvertViewMode::TagAdjust
                    && !self.run().locked()
                    && !self.session.files.is_empty()
                    && self.view.convert_tools.active_tool.is_some();
                if !convert_tool_open
                    && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter))
                {
                    let run = self.run();
                    let out = self
                        .session
                        .last_summary
                        .as_ref()
                        .and_then(|s| s.output_path.clone());
                    let primary = queue::convert_primary(ctx, &self.session, &self.settings, run);
                    if primary.enabled {
                        match primary.kind {
                            ConvertPrimaryKind::StartDirectConvert => {
                                actions.push(Action::Session(Command::BeginPlan {
                                    settings: self.settings.clone(),
                                    auto_start: true,
                                }));
                            }
                            ConvertPrimaryKind::StartExport => {
                                actions.push(Action::Session(Command::ProcessAll(
                                    self.settings.clone(),
                                )));
                            }
                            ConvertPrimaryKind::Stop => {
                                actions.push(Action::Session(Command::Stop));
                            }
                            ConvertPrimaryKind::RetryFailed => {
                                actions.push(Action::Session(Command::RetryFailedDirect(
                                    self.settings.clone(),
                                )));
                            }
                            ConvertPrimaryKind::OpenFolder => {
                                if let Some(path) = out {
                                    actions.push(Action::Reveal(path));
                                }
                            }
                            ConvertPrimaryKind::ResetToNew => {
                                actions.push(Action::Session(Command::Reset));
                            }
                        }
                    }
                }

                // Alt+Enter toggles the collapsed settings/inspector drawer on narrow viewports (§2.1, §6.3)
                if !typing
                    && ctx.content_rect().width() < RESPONSIVE_INSPECTOR_BREAKPOINT
                    && ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::Enter))
                {
                    match self.view.convert_mode {
                        ConvertViewMode::ConvertFocus => {
                            let next = !self.view.convert_narrow_settings_open;
                            self.view.convert_narrow_settings_open = next;
                            if !next {
                                self.view.advanced_open = false;
                                self.view.convert_detail_open = false;
                            }
                        }
                        ConvertViewMode::TagAdjust => {
                            self.view.convert_narrow_inspector_open =
                                !self.view.convert_narrow_inspector_open;
                        }
                    }
                }

                if self.view.convert_mode == ConvertViewMode::TagAdjust
                    && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K))
                    && !self.run().locked()
                    && !self.session.files.is_empty()
                    && !is_ogg_tags_disabled(&self.settings)
                {
                    self.view.convert_tools.toggle(ToolKind::AutoNumber);
                    self.view.advanced_open = false;
                }
                if !typing {
                    // Ctrl+Space / P: toggle play/pause or start selected/first Convert track (design §4.1).
                    // Never touches plain Space so table GridKey::Toggle and focused buttons stay intact.
                    if !matches!(self.run(), Run::Running | Run::Stopping)
                        && ctx.input_mut(|i| {
                            i.consume_key(Modifiers::COMMAND, Key::Space)
                                || i.consume_key(Modifiers::NONE, Key::P)
                        })
                    {
                        if matches!(
                            self.playback.status,
                            PlaybackStatus::Playing | PlaybackStatus::Paused
                        ) {
                            actions.push(Action::Playback(PlaybackCommand::TogglePlayPause));
                        } else if let Some(req) = self.preferred_convert_playback_request() {
                            actions.push(Action::Playback(PlaybackCommand::PlayTrack(req)));
                        }
                    }
                    // Conversion-side Undo and Redo of tag edits, tools and rules (§4.6, §6.3).
                    if ctx.input_mut(|i| {
                        i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
                            || i.consume_key(Modifiers::COMMAND, Key::Y)
                    }) && self.session.can_redo()
                    {
                        actions.push(Action::Session(Command::Redo));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Z))
                        && self.session.can_undo()
                    {
                        actions.push(Action::Session(Command::Undo));
                    }
                    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::A))
                        && !self.session.files.is_empty()
                    {
                        actions.push(Action::Session(Command::SelectAll));
                    }
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Delete))
                        && !self.run().locked()
                        && !self.session.selection.is_empty()
                    {
                        actions.push(Action::Session(Command::RemoveSelected));
                    }
                    if self.view.convert_mode == ConvertViewMode::TagAdjust
                        && !self.run().locked()
                        && !is_ogg_tags_disabled(&self.settings)
                        && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::V))
                    {
                        let target = self.current_convert_artwork_target();
                        actions.push(Action::PasteClipboardArtwork { target });
                    }
                    if self.view.convert_mode == ConvertViewMode::TagAdjust
                        && !self.view.convert_table.grid.has_focus(ctx)
                        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2))
                        && !self.run().locked()
                        && !is_ogg_tags_disabled(&self.settings)
                        && self.session.selection.len() == 1
                    {
                        if let Some(id) = self.session.selection.iter().next() {
                            let rows = self.session.track_rows(&self.settings);
                            if let Some(row) = rows.iter().find(|r| r.id == id && r.editable) {
                                let resolved = self.session.resolve_track(row, &self.settings);
                                self.view.convert_table.start_inline_edit(
                                    row.id,
                                    ConvertInlineColumn::Title,
                                    &resolved,
                                );
                            }
                        }
                    }
                }
            }
            AppMode::Metadata => {
                let metadata_tool_open = !self.metadata.is_busy()
                    && !self.metadata.items.is_empty()
                    && self.view.tools.active_tool.is_some();
                if !metadata_tool_open
                    && (ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::S))
                        || ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Enter)))
                    && !self.metadata.is_busy()
                    && self.metadata.has_dirty()
                {
                    actions.push(Action::Metadata(MetadataCommand::RequestSavePreview));
                }
                if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::F)) {
                    self.view.table.filter_open = true;
                    self.view.table.focus_search_requested = true;
                }
                // Alt+Enter opens the inspector over the sheet on narrow viewports (§4.2, §6.3)
                if !typing
                    && ctx.content_rect().width() < RESPONSIVE_INSPECTOR_BREAKPOINT
                    && ctx.input_mut(|i| i.consume_key(Modifiers::ALT, Key::Enter))
                {
                    self.view.metadata_inspector_open = !self.view.metadata_inspector_open;
                }
                if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::K)) {
                    self.view.tools.toggle(ToolKind::AutoNumber);
                }
                if !typing {
                    // Ctrl+Space / P: toggle play/pause or start selected/first Tag Edit track (design §4.1).
                    // Never touches plain Space so table GridKey::Toggle and focused buttons stay intact.
                    if !self.metadata.is_busy()
                        && ctx.input_mut(|i| {
                            i.consume_key(Modifiers::COMMAND, Key::Space)
                                || i.consume_key(Modifiers::NONE, Key::P)
                        })
                    {
                        if matches!(
                            self.playback.status,
                            PlaybackStatus::Playing | PlaybackStatus::Paused
                        ) {
                            actions.push(Action::Playback(PlaybackCommand::TogglePlayPause));
                        } else if let Some(req) = self.preferred_metadata_playback_request() {
                            actions.push(Action::Playback(PlaybackCommand::PlayTrack(req)));
                        }
                    }
                    if ctx.input_mut(|i| {
                        i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z)
                            || i.consume_key(Modifiers::COMMAND, Key::Y)
                    }) && self.metadata.can_redo()
                    {
                        actions.push(Action::Metadata(MetadataCommand::Redo));
                    } else if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::Z))
                        && self.metadata.can_undo()
                    {
                        actions.push(Action::Metadata(MetadataCommand::Undo));
                    }
                    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::A))
                        && !self.metadata.items.is_empty()
                    {
                        actions.push(Action::Metadata(MetadataCommand::SelectAllVisible));
                    }
                    if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Delete))
                        && !self.metadata.is_busy()
                        && !self.metadata.selection.is_empty()
                    {
                        actions.push(Action::Metadata(MetadataCommand::RemoveSelected));
                    }
                    if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::V))
                        && !self.metadata.is_busy()
                        && !self.metadata.selection.is_empty()
                    {
                        actions.push(Action::PasteClipboardArtwork {
                            target: ArtworkPickerTarget::MetadataSelected(
                                ArtworkAttachMode::ReplaceFront,
                            ),
                        });
                    }
                    if !self.view.table.grid.has_focus(ctx)
                        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F2))
                        && !self.metadata.is_busy()
                        && self.metadata.selection.len() == 1
                    {
                        if let Some(id) = self.metadata.selection.iter().next() {
                            if let Some(entry) = self.metadata.entry(id) {
                                self.view
                                    .table
                                    .start_inline_edit(entry, InlineColumn::Title);
                            }
                        }
                    }
                }
            }
        }
    }

    fn handle(&mut self, action: Action, ctx: &Context, frame: &eframe::Frame) {
        match action {
            Action::Pick => self.pick_convert_wavs(ctx, frame),
            Action::PickOutputDir => self.pick_output_dir(ctx, frame),
            Action::SetOutputDir(dir) => self.apply_output_dir(dir),
            Action::Reveal(path) => self.reveal(path, ctx),
            Action::Session(command) => {
                let starting_direct_run = matches!(
                    command,
                    Command::ProcessAll(_)
                        | Command::BeginPlan {
                            auto_start: true,
                            ..
                        }
                        | Command::RetryFailedDirect(_)
                );
                // Capture affected track IDs / paths before Session mutates for playback sync (§2.5).
                let removed_ids: Vec<EntryId> = match &command {
                    Command::Remove(id) => vec![*id],
                    Command::RemoveSelected => self.session.selection.iter().collect(),
                    _ => Vec::new(),
                };
                let requeued_track: Option<(EntryId, PathBuf)> = match &command {
                    Command::RequeueTrack(id) => self
                        .session
                        .files
                        .iter()
                        .find(|f| f.id == *id)
                        .and_then(|f| f.source.path.clone().map(|p| (*id, p))),
                    Command::RequeueAllCompleted => match self.playback.active.as_ref() {
                        Some(active) => match &active.context {
                            ActivePlaybackContext::ConvertCompleted {
                                source_id,
                                input_path,
                                ..
                            } => Some((*source_id, input_path.clone())),
                            _ => None,
                        },
                        None => None,
                    },
                    _ => None,
                };
                let is_reset = matches!(command, Command::Reset);
                let is_cancel_plan = matches!(command, Command::CancelPlan);
                if matches!(
                    command,
                    Command::ProcessAll(_)
                        | Command::BeginPlan { .. }
                        | Command::RetryFailed(_)
                        | Command::RetryFailedDirect(_)
                ) {
                    self.view.open_folder_error = None;
                    self.view.convert_notice = None;
                    self.view.format_guard_hint = false;
                    self.view.convert_table.cancel_inline_edit();
                    self.view.advanced_open = false;
                    self.view.convert_narrow_settings_open = false;
                    self.view.convert_detail_open = false;
                    self.view.convert_narrow_inspector_open = false;
                } else if matches!(
                    command,
                    Command::RequeueTrack(_) | Command::RequeueAllCompleted
                ) {
                    self.view.convert_detail_open = false;
                } else if is_reset {
                    self.view.convert_mode = ConvertViewMode::ConvertFocus;
                    self.view.open_folder_error = None;
                    self.view.convert_notice = None;
                    self.view.format_guard_hint = false;
                    self.view.convert_table.cancel_inline_edit();
                    self.view.convert_tools.active_tool = None;
                    self.view.convert_detail_open = false;
                    self.view.convert_narrow_inspector_open = false;
                }
                self.apply(command);
                if is_reset {
                    self.apply_playback(PlaybackCommand::OnWorkspaceReset);
                } else if !removed_ids.is_empty() {
                    self.apply_playback(PlaybackCommand::OnConvertTracksRemoved(removed_ids));
                } else if let Some((source_id, input_path)) = requeued_track {
                    self.apply_playback(PlaybackCommand::OnTrackRequeued {
                        source_id,
                        input_path,
                        normalize: self.settings.normalize_config(),
                    });
                } else if is_cancel_plan {
                    // Unlock SC-11 frozen preview settings when returning to live sidebar editing.
                    if let Some(active) = self.playback.active.as_mut() {
                        if let ActivePlaybackContext::ConvertQueued {
                            locked_settings, ..
                        } = &mut active.context
                        {
                            *locked_settings = false;
                        }
                    }
                    self.apply_playback(PlaybackCommand::UpdateNormalizeSettings(
                        self.settings.normalize_config(),
                    ));
                }
                if starting_direct_run
                    && matches!(
                        self.session.phase,
                        Phase::Planning { .. } | Phase::Running { .. }
                    )
                    && self.view.convert_mode == ConvertViewMode::TagAdjust
                {
                    self.view.convert_mode = ConvertViewMode::ConvertFocus;
                    self.view.convert_tools.active_tool = None;
                }
            }
            Action::SwitchMode(mode) => {
                if mode != self.view.mode {
                    self.apply_playback(PlaybackCommand::OnWorkspaceReset);
                }
                self.view.mode = mode;
                if mode == AppMode::Metadata && self.metadata.history.is_empty() {
                    self.apply_metadata(MetadataCommand::RequestRefreshHistory);
                }
            }
            Action::SetConvertMode(mode) => {
                self.view.convert_mode = mode;
                self.view.convert_table.cancel_inline_edit();
                self.view.convert_detail_open = false;
                self.view.convert_narrow_settings_open = false;
                match mode {
                    ConvertViewMode::ConvertFocus => {
                        self.view.convert_tools.active_tool = None;
                        self.view.convert_narrow_inspector_open = false;
                    }
                    ConvertViewMode::TagAdjust => {
                        // On narrow viewports (< 900 pt), pressing 「タグも整える」 immediately
                        // opens the foreground tag editor drawer (v2 §2.1 responsive spec).
                        if ctx.content_rect().width() < RESPONSIVE_INSPECTOR_BREAKPOINT {
                            self.view.convert_narrow_inspector_open = true;
                        }
                    }
                }
            }
            Action::OpenConvertDetail => {
                self.view.convert_detail_open = true;
                self.view.advanced_open = false;
                self.view.convert_narrow_settings_open = false;
            }
            Action::ApplyQuickPurpose(purpose) => {
                self.view.format_guard_hint = false;
                self.apply_quick_purpose(purpose);
            }
            Action::SendPathsToMetadata(paths) => {
                if paths.is_empty() {
                    return;
                }
                if self.metadata.is_busy() {
                    self.view.convert_notice = Some(ConvertNotice::warning(
                        "タグ編集が処理中のため送れませんでした。完了後にもう一度お試しください。",
                    ));
                    return;
                }
                if matches!(self.metadata.phase, MetadataPhase::PreviewingSave(_)) {
                    self.apply_metadata(MetadataCommand::CancelSavePreview);
                }
                if self.view.mode != AppMode::Metadata {
                    self.apply_playback(PlaybackCommand::OnWorkspaceReset);
                }
                self.view.mode = AppMode::Metadata;
                if self.metadata.history.is_empty() {
                    self.apply_metadata(MetadataCommand::RequestRefreshHistory);
                }
                self.apply_metadata(MetadataCommand::ScanPaths {
                    paths,
                    recursive: false,
                });
            }
            Action::SendMetadataToConvert => {
                let wavs = self.metadata.wav_paths_for_conversion();
                if !wavs.is_empty() && !self.run().locked() {
                    self.apply_playback(PlaybackCommand::OnWorkspaceReset);
                    self.add(&wavs);
                    self.view.mode = AppMode::Convert;
                }
            }
            Action::PickMetadataFiles => self.pick_metadata_files(ctx, frame),
            Action::PickMetadataFolder => self.pick_metadata_folder(ctx, frame),
            Action::PickArtworkFile { target } => self.pick_artwork_file(target, ctx, frame),
            Action::PasteClipboardArtwork { target } => self.paste_clipboard_artwork(target, ctx),
            Action::Metadata(cmd) => self.apply_metadata(cmd),
            Action::Playback(cmd) => self.apply_playback(cmd),
            Action::ApplyPreset(preset) => {
                self.view.format_guard_hint = false;
                self.apply_preset(*preset);
            }
            Action::OpenPresetModal => {
                self.view.preset_modal_open = true;
                self.view.preset_notice = None;
            }
            Action::SaveCurrentConvertPreset { name, description } => {
                self.save_current_convert_preset(&name, description);
            }
            Action::DeleteUserPreset(name) => {
                self.delete_user_preset(&name);
            }
            Action::SetThemeMode(mode) => {
                self.view.prefs.theme = mode;
                self.apply_and_save_preferences(ctx);
            }
            Action::SetZoom(zoom) => {
                self.view.prefs.zoom_factor = zoom;
                self.apply_and_save_preferences(ctx);
            }
            Action::SetReduceMotion(reduce) => {
                self.view.prefs.reduce_motion = reduce;
                self.apply_and_save_preferences(ctx);
            }
            Action::OpenKeys => self.view.keys_open = true,
            Action::DismissConvertNotice => self.view.convert_notice = None,
            Action::DismissPresetNotice => self.view.preset_notice = None,
        }
    }

    /// The display settings take effect and are kept for the next start (§6.2, §8.1).
    fn apply_and_save_preferences(&self, ctx: &Context) {
        theme::apply_preferences(ctx, &self.view.prefs);
        let _ = theme::save_ui_preferences_to(&self.view.prefs_path, &self.view.prefs);
    }

    /// Ctrl+＋ / − / 0 zoom through egui; the new size is kept like a menu choice,
    /// within the range the settings file accepts (§6.2).
    fn keep_keyboard_zoom(&mut self, ctx: &Context) {
        let zoom = ctx.zoom_factor();
        // Only a change egui made itself counts; a menu choice is already in the settings.
        if (zoom - self.view.zoom_seen).abs() <= 0.001 {
            return;
        }
        self.view.zoom_seen = zoom;
        let kept = theme::clamp_zoom(zoom);
        if (kept - self.view.prefs.zoom_factor).abs() > 0.001 {
            self.view.prefs.zoom_factor = kept;
            self.apply_and_save_preferences(ctx);
        } else if (kept - zoom).abs() > 0.001 {
            ctx.set_zoom_factor(kept);
        }
    }

    fn apply_quick_purpose(&mut self, purpose: settings::QuickPurpose) {
        if self.run().locked() {
            return;
        }
        let builtin_convert_payload = |name: &str| {
            builtin_presets().into_iter().find_map(|preset| {
                if preset.name == name {
                    match preset.payload {
                        PresetPayload::Convert(payload) => Some(*payload),
                        _ => None,
                    }
                } else {
                    None
                }
            })
        };
        match purpose {
            settings::QuickPurpose::StandardWav => {
                let output_dir = self.settings.output_dir.clone();
                self.settings = Settings {
                    output_dir,
                    ..Settings::default()
                };
            }
            settings::QuickPurpose::DeliveryMaster => {
                if let Some(payload) = builtin_convert_payload("配信マスター") {
                    apply_convert_preset_to_settings(&payload, &mut self.settings);
                }
            }
            settings::QuickPurpose::LightOgg => {
                if let Some(payload) = builtin_convert_payload("軽量 OGG") {
                    apply_convert_preset_to_settings(&payload, &mut self.settings);
                }
            }
        }
    }

    fn apply_preset(&mut self, preset: Preset) {
        self.view.preset_notice = None;
        match preset.payload {
            PresetPayload::Convert(payload) => {
                if self.run().locked() {
                    self.view.preset_notice =
                        Some("変換処理中は変換プリセットを適用できません。".to_owned());
                    return;
                }
                let rule_count = payload.transform_actions.len();
                let has_name_format = payload.filename_template.is_some();
                let rules_readable = check_rules(&payload.transform_actions).is_ok()
                    && payload
                        .filename_template
                        .as_deref()
                        .is_none_or(|t| Template::parse(t).is_ok());
                apply_convert_preset_to_settings(&payload, &mut self.settings);
                if let Some(patch) = payload.metadata_patch {
                    self.apply(Command::SetBatchMetadataPatch(Box::new(patch)));
                }
                // Rules and the output name come with the preset (G5); unreadable ones are said so.
                if (rule_count > 0 || has_name_format) && rules_readable {
                    self.apply(Command::SetRules {
                        rules: payload.transform_actions,
                        output_name_template: payload.filename_template,
                    });
                }
                self.view.mode = AppMode::Convert;
                let mut msg = format!("変換プリセット「{}」を適用しました。", preset.name);
                if !rules_readable {
                    msg.push_str(
                        "このプリセットのルールは書式を読み取れないため、使っていません。",
                    );
                } else if rule_count > 0 || has_name_format {
                    let mut parts = Vec::new();
                    if rule_count > 0 {
                        parts.push(format!("ルール {rule_count} 件"));
                    }
                    if has_name_format {
                        parts.push("出力ファイル名の書式".to_owned());
                    }
                    msg.push_str(&format!("{}も適用しました。", parts.join("と")));
                }
                self.view.preset_notice = Some(msg);
            }
            PresetPayload::TagTemplate(payload) => {
                if self.view.mode == AppMode::Convert {
                    if self.run().locked() {
                        self.view.preset_notice =
                            Some("変換処理中はタグプリセットを適用できません。".to_owned());
                        return;
                    }
                    let rules_readable = check_rules(&payload.actions).is_ok()
                        && payload
                            .rename_pattern
                            .as_deref()
                            .is_none_or(|t| Template::parse(t).is_ok());
                    if !rules_readable {
                        self.view.preset_notice = Some(format!(
                            "プリセット「{}」を適用できませんでした。プリセットの書式を確認してください。",
                            preset.name
                        ));
                        return;
                    }
                    if let Some(opts) = payload.write_options {
                        self.settings.keep_c2pa = !opts.strip_c2pa;
                        self.settings.metadata_options.wav_tag_policy = opts.wav_tag_policy;
                        self.settings.metadata_options.id3v2_version = opts.id3v2_version;
                    }
                    if let Some(pattern) = payload.rename_pattern {
                        self.view.convert_tools.tag2fn_pattern = pattern.clone();
                        self.apply(Command::SetOutputNameTemplate(Some(pattern)));
                    }
                    let selected_editable_ids: Vec<EntryId> = {
                        let rows = self.session.track_rows(&self.settings);
                        rows.iter()
                            .filter(|r| self.session.selection.contains(r.id) && r.editable)
                            .map(|r| r.id)
                            .collect()
                    };
                    if let Some(patch) = payload.patch {
                        let scope = if !selected_editable_ids.is_empty() {
                            EditScope::Tracks(selected_editable_ids.clone())
                        } else {
                            EditScope::Batch
                        };
                        self.apply(Command::ApplyMetadataEdit {
                            scope,
                            patch: Box::new(patch),
                        });
                    }
                    if !payload.actions.is_empty() {
                        for action in &payload.actions {
                            match action {
                                TagAction::StripC2pa => self.settings.keep_c2pa = false,
                                TagAction::SyncWavTags => {
                                    self.settings.metadata_options.wav_tag_policy =
                                        WavTagPolicy::Id3AndListInfoSync;
                                }
                                _ => {}
                            }
                        }
                        if !selected_editable_ids.is_empty() {
                            let eval_result = {
                                let rows = self.session.track_rows(&self.settings);
                                let targets: Vec<&TrackRow<'_>> = rows
                                    .iter()
                                    .filter(|r| self.session.selection.contains(r.id) && r.editable)
                                    .collect();
                                let befores: Vec<_> = targets
                                    .iter()
                                    .map(|r| self.session.resolve_track(r, &self.settings).values())
                                    .collect();
                                let snapshots: Vec<_> = targets
                                    .iter()
                                    .zip(&befores)
                                    .map(|(r, meta)| tools::track_snapshot(r, meta))
                                    .collect();
                                evaluate_actions(&snapshots, &payload.actions).map(|output| {
                                    let patches: Vec<(EntryId, TagPatch)> = targets
                                        .iter()
                                        .zip(&befores)
                                        .zip(output.items)
                                        .map(|((r, before), item)| {
                                            (r.id, diff_to_tag_patch(before, &item.after))
                                        })
                                        .filter(|(_, patch)| !patch.is_empty())
                                        .collect();
                                    (patches, output.option_overrides)
                                })
                            };
                            match eval_result {
                                Ok((patches, overrides)) => {
                                    if !patches.is_empty() {
                                        self.apply(Command::ApplyTrackPatches(patches));
                                    }
                                    if overrides.force_strip_c2pa {
                                        self.settings.keep_c2pa = false;
                                    }
                                    if overrides.force_wav_sync {
                                        self.settings.metadata_options.wav_tag_policy =
                                            WavTagPolicy::Id3AndListInfoSync;
                                        if !self
                                            .session
                                            .rules()
                                            .iter()
                                            .any(|r| matches!(r, TagAction::SyncWavTags))
                                        {
                                            self.apply(Command::AddRule(TagAction::SyncWavTags));
                                        }
                                    }
                                }
                                Err(_) => {
                                    self.view.preset_notice = Some(format!(
                                        "プリセット「{}」を適用できませんでした。プリセットの書式を確認してください。",
                                        preset.name
                                    ));
                                    return;
                                }
                            }
                        } else {
                            let mut next_rules = self.session.rules().to_vec();
                            for action in payload.actions {
                                if !next_rules.contains(&action) {
                                    next_rules.push(action);
                                }
                            }
                            let output_name_template =
                                self.session.output_name_template().map(str::to_owned);
                            self.apply(Command::SetRules {
                                rules: next_rules,
                                output_name_template,
                            });
                        }
                    }
                    if !self.session.files.is_empty() {
                        self.view.convert_mode = ConvertViewMode::TagAdjust;
                    }
                    self.view.preset_notice = Some(if self.session.files.is_empty() {
                        format!(
                            "タグプリセット「{}」を変換のタグ調整に適用しました。WAV ファイルを追加すると反映されます。",
                            preset.name
                        )
                    } else {
                        format!(
                            "タグプリセット「{}」を変換のタグ調整に適用しました。",
                            preset.name
                        )
                    });
                    return;
                }

                if self.metadata.is_busy() {
                    self.metadata.last_notice =
                        Some("処理中のためプリセットを適用できません。".to_owned());
                    return;
                }
                if let Some(opts) = payload.write_options {
                    let mut next = self.metadata.edit_settings.clone();
                    next.write = opts;
                    self.apply_metadata(MetadataCommand::UpdateEditSettings(Box::new(next)));
                }
                if let Some(pattern) = payload.rename_pattern {
                    self.view.tools.tag2fn_pattern = pattern;
                }
                if let Some(patch) = payload.patch {
                    if !self.metadata.selection.is_empty() {
                        self.apply_metadata(MetadataCommand::ApplyPatchToSelection {
                            patch: Box::new(patch),
                            description: format!("プリセット「{}」", preset.name),
                            coalesce_key: None,
                        });
                    }
                }
                if !payload.actions.is_empty() {
                    let visible = self.metadata.visible_indices();
                    let targets: Vec<_> = {
                        let sel = self.metadata.selected_entries();
                        if !sel.is_empty() {
                            sel
                        } else {
                            visible
                                .iter()
                                .map(|&idx| &self.metadata.items[idx])
                                .collect()
                        }
                    };
                    if targets.is_empty() {
                        self.metadata.last_notice = Some(format!(
                            "プリセット「{}」を選択しました。対象ファイルを追加してください。",
                            preset.name
                        ));
                    } else {
                        let snapshots: Vec<_> =
                            targets.iter().map(|e| e.draft_snapshot()).collect();
                        match evaluate_actions(&snapshots, &payload.actions) {
                            Ok(output) => {
                                self.apply_metadata(MetadataCommand::StageActionResults {
                                    output: Box::new(output),
                                    description: format!("プリセット「{}」", preset.name),
                                });
                            }
                            Err(_) => {
                                self.metadata.last_error = Some(format!(
                                    "プリセット「{}」を適用できませんでした。プリセットの書式を確認してください。",
                                    preset.name
                                ));
                            }
                        }
                    }
                }
            }
            PresetPayload::Artwork(payload) => {
                self.view
                    .inspector
                    .apply_artwork_preset(payload.optimize.clone());
                self.view.inspector.optimize_open = true;
                if self.view.mode == AppMode::Metadata && !self.metadata.selection.is_empty() {
                    self.metadata.last_notice = Some(format!(
                        "ジャケット最適化プリセット「{}」を読み込みました。",
                        preset.name
                    ));
                } else {
                    self.view.preset_notice = Some(format!(
                        "ジャケット最適化プリセット「{}」を読み込みました。",
                        preset.name
                    ));
                }
            }
        }
    }

    /// The current Convert setup as a preset, including rules and the output name (G5).
    fn current_convert_preset(&self) -> ConvertPresetPayload {
        let mut payload = settings_to_convert_preset(
            &self.settings,
            (!self.session.batch_metadata_patch.is_empty())
                .then(|| self.session.batch_metadata_patch.clone()),
        );
        payload.transform_actions = self.session.rules().to_vec();
        payload.filename_template = self.session.output_name_template().map(ToOwned::to_owned);
        payload
    }

    fn save_current_convert_preset(&mut self, name: &str, description: String) {
        let payload = self.current_convert_preset();
        let store = PresetStore::open_default();
        match serde_json::to_value(&payload)
            .map_err(|e| crate::error::AppError::Metadata(e.to_string()))
            .and_then(|val| {
                store.save(
                    name,
                    PresetKind::Convert,
                    (!description.trim().is_empty()).then_some(description),
                    val,
                    true,
                )
            }) {
            Ok(saved) => {
                self.presets = store
                    .list(PresetKindFilter::All)
                    .unwrap_or_else(|_| builtin_presets());
                self.view.preset_save_name.clear();
                self.view.preset_save_desc.clear();
                self.view.preset_notice =
                    Some(format!("プリセット「{}」を登録しました。", saved.name));
            }
            Err(err) => {
                let reason = if err.code() == "metadata_error" {
                    "名前の長さと文字、登録済みのプリセットの数を確認してください。".to_owned()
                } else {
                    ProcessingError::from(&err).reason_ja()
                };
                self.view.preset_notice =
                    Some(format!("プリセットを登録できませんでした。{reason}"));
            }
        }
    }

    fn delete_user_preset(&mut self, name: &str) {
        let store = PresetStore::open_default();
        match store.delete(name) {
            Ok(deleted) => {
                self.presets = store
                    .list(PresetKindFilter::All)
                    .unwrap_or_else(|_| builtin_presets());
                self.view.preset_notice = Some(format!("プリセット「{deleted}」を削除しました。"));
            }
            Err(err) => {
                let reason = match err.code() {
                    "builtin_preset_immutable" => {
                        "組み込みのプリセットは削除できません。".to_owned()
                    }
                    "preset_not_found" => "このプリセットは見つかりません。".to_owned(),
                    _ => ProcessingError::from(&err).reason_ja(),
                };
                self.view.preset_notice =
                    Some(format!("プリセットを削除できませんでした。{reason}"));
            }
        }
    }

    /// Runs `rfd` on its own thread (COM there cannot clash with winit's on the UI thread).
    fn pick_convert_wavs(&mut self, ctx: &Context, frame: &eframe::Frame) {
        if self.view.picking {
            return;
        }
        self.view.picking = true;
        let dialog = rfd::FileDialog::new()
            .add_filter("WAV ファイル", &["wav"])
            .set_parent(frame);
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = dialog.pick_files().unwrap_or_default();
            let _ = notices.send(Notice::PickedConvert(picked));
            ctx.request_repaint();
        });
    }

    fn preferred_output_picker_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = self.settings.output_dir.as_ref().filter(|d| d.is_dir()) {
            return Some(dir.clone());
        }
        self.session
            .files
            .iter()
            .filter_map(|f| f.source.path.as_deref().and_then(std::path::Path::parent))
            .find(|p| p.is_dir())
            .map(std::path::Path::to_path_buf)
    }

    fn pick_output_dir(&mut self, ctx: &Context, frame: &eframe::Frame) {
        if self.view.picking || !matches!(self.run(), Run::Idle | Run::Ready) {
            return;
        }
        self.view.picking = true;
        let mut dialog = rfd::FileDialog::new()
            .set_title("出力先フォルダーを選択")
            .set_parent(frame);
        if let Some(dir) = self.preferred_output_picker_dir() {
            dialog = dialog.set_directory(dir);
        }
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = dialog.pick_folder();
            let _ = notices.send(Notice::PickedOutputDir(picked));
            ctx.request_repaint();
        });
    }

    /// Validates and applies a chosen conversion output folder (`None` resets to each
    /// input's own folder). When currently on `Phase::Ready`, replans live.
    #[doc(hidden)]
    pub fn apply_output_dir(&mut self, dir: Option<PathBuf>) {
        if !matches!(self.run(), Run::Idle | Run::Ready) {
            return;
        }
        if let Some(ref path) = dir {
            if let Err(err) = validate_output_dir(path) {
                self.view.convert_notice = Some(ConvertNotice::danger(format!(
                    "出力先フォルダーを設定できませんでした。{}",
                    ProcessingError::from(&err).reason_ja()
                )));
                return;
            }
        }
        self.view.convert_notice = None;
        self.settings.output_dir = dir.clone();
        if matches!(self.session.phase, Phase::Ready(_)) {
            self.apply(Command::ReplanOutputDir(dir));
        }
    }

    fn pick_metadata_files(&mut self, ctx: &Context, frame: &eframe::Frame) {
        if self.view.picking {
            return;
        }
        self.view.picking = true;
        let dialog = rfd::FileDialog::new()
            .add_filter(
                "音声ファイル (WAV / MP3 / OGG / FLAC)",
                &["wav", "mp3", "ogg", "flac"],
            )
            .set_parent(frame);
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = dialog.pick_files().unwrap_or_default();
            let _ = notices.send(Notice::PickedMetadataFiles(picked));
            ctx.request_repaint();
        });
    }

    fn pick_metadata_folder(&mut self, ctx: &Context, frame: &eframe::Frame) {
        if self.view.picking {
            return;
        }
        self.view.picking = true;
        let dialog = rfd::FileDialog::new().set_parent(frame);
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = dialog.pick_folder();
            let _ = notices.send(Notice::PickedMetadataFolder(picked));
            ctx.request_repaint();
        });
    }

    fn pick_artwork_file(
        &mut self,
        target: ArtworkPickerTarget,
        ctx: &Context,
        frame: &eframe::Frame,
    ) {
        if self.view.picking {
            return;
        }
        self.view.picking = true;
        let dialog = rfd::FileDialog::new()
            .add_filter(
                "画像ファイル (PNG / JPEG / WebP)",
                &["png", "jpg", "jpeg", "webp"],
            )
            .set_parent(frame);
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = dialog.pick_file();
            let _ = notices.send(Notice::PickedArtwork {
                target,
                path: picked,
            });
            ctx.request_repaint();
        });
    }

    /// Reads an RGBA image from the OS clipboard on a background thread and encodes
    /// it to PNG bytes for artwork attachment (§4.3.2).
    fn paste_clipboard_artwork(&mut self, target: ArtworkPickerTarget, ctx: &Context) {
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = read_clipboard_image_as_png();
            let _ = notices.send(Notice::ClipboardArtwork { target, result });
            ctx.request_repaint();
        });
    }

    /// Selects the output file in Explorer on a helper thread.
    fn reveal(&mut self, path: PathBuf, ctx: &Context) {
        self.view.open_folder_error = None;
        let notices = self.view.notices.0.clone();
        let ctx = ctx.clone();
        // Tag Edit opens a file's own folder; Convert opens where it wrote the outputs.
        let message = if self.view.mode == AppMode::Metadata {
            "ファイルの場所を開けませんでした。ファイルが移動または削除されていないか確認してください。"
        } else {
            "出力先フォルダーを開けませんでした。フォルダーが移動または削除されていないか確認してください。"
        };
        std::thread::spawn(move || {
            if opener::reveal(&path).is_err() {
                let _ = notices.send(Notice::RevealFailed(message.to_owned()));
                ctx.request_repaint();
            }
        });
    }

    /// Resolves the target track for `Ctrl+Space` / `P` in Convert mode (design §4.1):
    /// first selected playable row, or else the first playable row in display order.
    fn preferred_convert_playback_request(&self) -> Option<PlaybackTrackRequest> {
        if let Phase::Ready(plan) = &self.session.phase {
            // Match `confirm::build_convert_confirm_model` strictly: only rows that appear in
            // the confirmation table (`plan.entries`) are eligible, using `plan.settings`.
            let planned_ids: std::collections::HashSet<EntryId> =
                plan.entries.iter().map(|e| e.id).collect();
            let rows = self.session.track_rows(&plan.settings);
            let visible_rows: Vec<_> = rows
                .iter()
                .filter(|row| {
                    row.formats
                        .iter()
                        .any(|slot| slot.entry_id.is_some_and(|id| planned_ids.contains(&id)))
                })
                .collect();
            let selected_first = visible_rows
                .iter()
                .copied()
                .filter(|r| self.session.selection.contains(r.id))
                .chain(visible_rows.iter().copied());
            for row in selected_first {
                if row.is_selection_error() {
                    continue;
                }
                if let Some(path) = row.primary.source.path.clone() {
                    return Some(PlaybackTrackRequest::ConvertQueued {
                        source_id: row.id,
                        path,
                        file_name: row.primary.source.name.clone(),
                        normalize: plan.settings.normalize_config(),
                        locked_settings: true,
                    });
                }
            }
            return None;
        }

        let rows = self.session.track_rows(&self.settings);
        let selected_first = rows
            .iter()
            .filter(|r| self.session.selection.contains(r.id))
            .chain(rows.iter());

        for row in selected_first {
            if let Some(req) = queue::convert_track_playback_request(
                row,
                &self.settings,
                self.session.last_run_settings.as_ref(),
                None,
            ) {
                return Some(req);
            }
        }
        None
    }

    /// Resolves the target track for `Ctrl+Space` / `P` in Tag Edit mode (design §4.1):
    /// first selected visible entry, or else the first visible entry in display order.
    fn preferred_metadata_playback_request(&self) -> Option<PlaybackTrackRequest> {
        let visible = self
            .view
            .metadata_cache
            .as_ref()
            .filter(|c| c.revision == self.metadata.revision())
            .map(|c| c.visible.clone())
            .unwrap_or_else(|| self.metadata.visible_indices());
        let selected = visible
            .iter()
            .map(|&idx| &self.metadata.items[idx])
            .find(|e| self.metadata.selection.contains(e.id));
        let target = selected.or_else(|| visible.first().map(|&idx| &self.metadata.items[idx]))?;
        Some(metadata_table::metadata_track_playback_request(target))
    }
}

fn normalize_configs_eq(a: Option<NormalizeConfig>, b: Option<NormalizeConfig>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => {
            let fade_eq = match (x.fade_out, y.fade_out) {
                (None, None) => true,
                (Some(fx), Some(fy)) => {
                    fx.fade_len_ms == fy.fade_len_ms
                        && fx.detect_window_ms == fy.detect_window_ms
                        && (fx.threshold_dbfs - fy.threshold_dbfs).abs() <= f32::EPSILON
                }
                _ => false,
            };
            x.head_ms == y.head_ms
                && x.tail_ms == y.tail_ms
                && (x.silence_threshold_dbfs - y.silence_threshold_dbfs).abs() <= f32::EPSILON
                && fade_eq
        }
        _ => false,
    }
}

fn read_clipboard_image_as_png() -> Result<Vec<u8>, String> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|_| "クリップボードを開けませんでした。もう一度貼り付けてください。".to_owned())?;
    let image = clipboard
        .get_image()
        .map_err(|_| "クリップボードに貼り付け可能な画像がありません。".to_owned())?;
    let width = u32::try_from(image.width)
        .map_err(|_| "クリップボード画像の幅が上限を超えています。".to_owned())?;
    let height = u32::try_from(image.height)
        .map_err(|_| "クリップボード画像の高さが上限を超えています。".to_owned())?;
    encode_rgba_to_png(width, height, &image.bytes).map_err(|_| {
        "クリップボードの画像を読み取れませんでした。画像をコピーし直してください。".to_owned()
    })
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.receive(ctx);
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect()
        });
        self.handle_dropped_files(dropped, ctx);
        // Widgets change the settings directly; rules must read the tags outputs inherit.
        let inherited = inherits_input_tags(self.settings.copy_metadata, self.settings.formats);
        self.apply(Command::SetInputTagsInherited(inherited));
        self.keep_keyboard_zoom(ctx);
        theme::sync_hairlines(ctx);
        self.guard_close(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        let run = self.run();
        let mut actions = Vec::new();
        keyboard::begin_frame(ui.ctx());
        self.handle_shortcuts(ui.ctx(), &mut actions);
        let hovering = match self.view.mode {
            AppMode::Convert => ui.input(|i| !i.raw.hovered_files.is_empty()),
            AppMode::Metadata => {
                !self.metadata.is_busy() && ui.input(|i| !i.raw.hovered_files.is_empty())
            }
        };
        let p = theme::palette(ui.ctx());
        theme::paint_background(ui, ui.max_rect());

        // Refresh cached Tag Edit derived counters & visible order only when
        // `metadata.revision()` changes so steady frames avoid per-track scans (B9).
        let meta_rev = self.metadata.revision();
        let meta_cache_valid = self
            .view
            .metadata_cache
            .as_ref()
            .is_some_and(|c| c.revision == meta_rev);
        if !meta_cache_valid {
            let visible_computed = self.view.mode == AppMode::Metadata;
            let visible = if visible_computed {
                self.metadata.visible_indices()
            } else {
                Vec::new()
            };
            let totals = metadata_tools::ChangeTotals::of(&self.metadata);
            let wav_count = self.metadata.wav_count_for_conversion();
            self.view.metadata_cache = Some(MetadataViewCache {
                revision: meta_rev,
                visible_computed,
                visible,
                totals,
                wav_count,
            });
        } else if self.view.mode == AppMode::Metadata
            && self
                .view
                .metadata_cache
                .as_ref()
                .is_some_and(|c| !c.visible_computed)
        {
            let visible = self.metadata.visible_indices();
            if let Some(cache) = self.view.metadata_cache.as_mut() {
                cache.visible = visible;
                cache.visible_computed = true;
            }
        }
        let (meta_totals, meta_wav_count) = self
            .view
            .metadata_cache
            .as_ref()
            .map_or((metadata_tools::ChangeTotals::default(), 0), |c| {
                (c.totals, c.wav_count)
            });
        let meta_dirty_files = meta_totals.files;

        // Top header (48 px tall = 8 + 32 + 8, exact 4 px grid; §4.2, §4.3 #1, B3)
        let header_status =
            resolve_header_run_status(&self.session, &self.metadata, self.view.mode);
        let header_resp = egui::Panel::top("header")
            .frame(
                Frame::new()
                    .fill(p.bg_surface)
                    .inner_margin(Margin::symmetric(
                        theme::SPACE_4 as i8,
                        theme::SPACE_2 as i8,
                    )),
            )
            .show_separator_line(false)
            .show(ui, |ui| {
                keyboard::region(ui, Region::Header, |ui| {
                    header(
                        ui,
                        &self.view.icons,
                        self.view.mode,
                        &self.view.prefs,
                        meta_dirty_files,
                        header_status.as_ref(),
                        &self.presets,
                        run.locked() && self.view.mode == AppMode::Convert,
                        &mut actions,
                    )
                })
            });
        theme::hline_hair(
            ui,
            header_resp.response.rect.x_range(),
            header_resp.response.rect.bottom(),
            p.line_hair,
        );
        self.view.header_bottom = header_resp.response.rect.bottom();
        // Only draw the fallback 2 px header-edge progress line when narrow/zoomed viewports
        // could not fit the inline header status bar (avoids duplicate progress bars; §4.3 #1).
        if !header_resp.inner {
            if let Some(
                HeaderRunStatus::ConvertRunning { done, total, .. }
                | HeaderRunStatus::MetadataSaving { done, total, .. },
            ) = &header_status
            {
                if *total > 0 {
                    let frac = (*done as f32 / *total as f32).clamp(0.03, 1.0);
                    paint_brand_progress_line(
                        ui,
                        Rect::from_min_max(
                            pos2(
                                header_resp.response.rect.left(),
                                header_resp.response.rect.bottom() - 2.0,
                            ),
                            pos2(
                                header_resp.response.rect.right(),
                                header_resp.response.rect.bottom(),
                            ),
                        ),
                        frac,
                    );
                }
            }
        }

        match self.view.mode {
            AppMode::Convert => {
                if self.session.files.is_empty()
                    && self.view.convert_mode != ConvertViewMode::ConvertFocus
                {
                    self.view.convert_mode = ConvertViewMode::ConvertFocus;
                    self.view.convert_detail_open = false;
                    self.view.convert_tools.active_tool = None;
                }
                let content = ui.ctx().content_rect();
                let wide = content.width() >= RESPONSIVE_INSPECTOR_BREAKPOINT;

                // Top bar under header:
                // - Wide ConvertFocus (>= 900 pt) & Ready confirmation: NO top bar (settings live in Left Panel).
                // - Narrow ConvertFocus (< 900 pt): compact 2-row narrow bar (76 pt; v2 §2.1, B2).
                // - TagAdjust (expanded on demand): compact 40 pt summary bar with [← 変換設定に戻る].
                if run != Run::Ready {
                    match self.view.convert_mode {
                        ConvertViewMode::ConvertFocus if !wide => {
                            let compact_h = content.height() <= 400.0;
                            let dock_tight =
                                content.height() <= 600.0 && self.playback.is_dock_visible();
                            // v3 §3.4: 4 pt top / 12 pt bottom margin (+ 4 pt toolbar top = 16 pt to toolbar);
                            // keep 4 pt compact margin on <= 400 pt viewports (B1) or while a playback dock
                            // shares height on <= 600 pt (preserves SC-17 V1 >= 6 rows).
                            let bar_margin = if compact_h || dock_tight {
                                Margin::symmetric(theme::SPACE_3 as i8, theme::SPACE_1 as i8)
                            } else {
                                Margin {
                                    left: theme::SPACE_3 as i8,
                                    right: theme::SPACE_3 as i8,
                                    top: theme::SPACE_1 as i8,
                                    bottom: theme::SPACE_3 as i8,
                                }
                            };
                            let bar_resp = egui::Panel::top("convert-narrow-bar")
                                .frame(Frame::new().fill(p.bg_surface).inner_margin(bar_margin))
                                .show_separator_line(false)
                                .show(ui, |ui| {
                                    keyboard::region(ui, Region::Settings, |ui| {
                                        settings::show_narrow_convert_bar(
                                            ui,
                                            &self.session,
                                            &mut self.settings,
                                            run,
                                            dock_tight,
                                            &mut self.view.convert_narrow_settings_open,
                                            &mut self.view.advanced_open,
                                            &mut self.view.format_guard_hint,
                                            &mut actions,
                                        );
                                    });
                                });
                            theme::hline_hair(
                                ui,
                                bar_resp.response.rect.x_range(),
                                bar_resp.response.rect.bottom(),
                                p.line_hair,
                            );
                        }
                        ConvertViewMode::TagAdjust => {
                            let bar_resp = egui::Panel::top("convert-tag-adjust-summary")
                                .frame(Frame::new().fill(p.bg_surface).inner_margin(
                                    Margin::symmetric(theme::SPACE_4 as i8, theme::SPACE_1 as i8),
                                ))
                                .show_separator_line(false)
                                .show(ui, |ui| {
                                    keyboard::region(ui, Region::Settings, |ui| {
                                        settings::show_tag_adjust_summary_bar(
                                            ui,
                                            &self.settings,
                                            &mut self.view.advanced_open,
                                            &mut actions,
                                        );
                                    });
                                });
                            theme::hline_hair(
                                ui,
                                bar_resp.response.rect.x_range(),
                                bar_resp.response.rect.bottom(),
                                p.line_hair,
                            );
                        }
                        ConvertViewMode::ConvertFocus => {}
                    }
                }

                egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let notices = queue::ExecutionNotices::new(
                            ui,
                            &self.session,
                            &self.settings,
                            run,
                            self.view.open_folder_error.as_deref(),
                        );
                        let avail_w = ui.available_width();
                        // Never more than the room above the bar, so the bar and its main button stay in view (B1).
                        let body_h = (ui.available_height() - notices.height()).max(0.0);

                        // Compute track rows once per frame and share between workspace and bar.
                        let rows = self.session.track_rows(&self.settings);

                        // Main workspace (2-pane Settings + Sheet/Empty, TagAdjust, or Ready Confirm)
                        // rendered first so keyboard Tab order follows visual top-to-bottom order.
                        fixed_body(ui, vec2(avail_w, body_h), |ui| {
                            fade_in_panel(
                                ui,
                                "convert-workspace",
                                (run == Run::Ready, self.view.convert_mode),
                            );
                            convert_workspace(
                                ui,
                                &self.session,
                                &rows,
                                &mut self.settings,
                                &self.playback,
                                &mut self.view,
                                run,
                                hovering,
                                &mut actions,
                            );
                        });

                        // Fixed bottom execution bar (Role::Status; v2 §2.6 #4, §2.7, A9, AC10)
                        let convert_tool_open = self.view.convert_mode
                            == ConvertViewMode::TagAdjust
                            && !run.locked()
                            && !self.session.files.is_empty()
                            && self.view.convert_tools.active_tool.is_some();
                        keyboard::region(ui, Region::ExecBar, |ui| {
                            queue::show_execution_bar(
                                ui,
                                &self.session,
                                &rows,
                                &self.settings,
                                run,
                                convert_tool_open,
                                &notices,
                                &mut actions,
                            );
                        });
                    });
            }
            AppMode::Metadata => {
                // Permanent 32 pt "Direct Edit Mode" band directly below header across ALL
                // Tag Edit states (empty, loaded, editing, save confirm, busy; v2 §2.6 #3, AC8).
                let band_resp = egui::Panel::top("metadata-direct-edit-band")
                    .frame(Frame::new().fill(p.bg_raised).inner_margin(Margin {
                        left: theme::SPACE_4 as i8,
                        right: theme::SPACE_4 as i8,
                        top: 0,
                        bottom: 0,
                    }))
                    .show_separator_line(false)
                    .show(ui, |ui| {
                        show_direct_edit_mode_band(ui);
                    });
                let band_rect = band_resp.response.rect;
                theme::hline_hair(ui, band_rect.x_range(), band_rect.bottom(), p.warning);
                self.view.header_bottom = band_rect.bottom();

                // Convert's frame: the workspace (or the confirmation view in its place) over
                // the fixed 56 px execution bar (visual order == Tab order; §4.2, §4.7, U14).
                let ws_resp = egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let previewing =
                            matches!(self.metadata.phase, MetadataPhase::PreviewingSave(_));
                        fade_in_panel(ui, "metadata-workspace", previewing);
                        let avail_w = ui.available_width();
                        let body_h = (ui.available_height() - theme::EXEC_BAR_HEIGHT).max(0.0);
                        fixed_body(ui, vec2(avail_w, body_h), |ui| {
                            if let MetadataPhase::PreviewingSave(plan) = &self.metadata.phase {
                                let dock_h = playback_bar::dock_height(ui.ctx(), &self.playback);
                                let confirm_h = (body_h - dock_h).max(0.0);
                                ui.spacing_mut().item_spacing.y = 0.0;
                                fixed_body(ui, vec2(avail_w, confirm_h), |ui| {
                                    keyboard::region(ui, Region::Table, |ui| {
                                        confirm::show_metadata_confirm_view(
                                            ui,
                                            &self.metadata,
                                            plan,
                                            &mut self.view.tools.save_options_open,
                                            &mut self.view.confirm,
                                            &mut actions,
                                        );
                                    });
                                });
                                if dock_h > 0.0 {
                                    playback_bar::show_playback_dock(
                                        ui,
                                        &self.playback,
                                        &self.settings,
                                        avail_w,
                                        &mut actions,
                                    );
                                }
                            } else {
                                self.metadata_body(ui, hovering, &mut actions);
                            }
                        });
                        let metadata_tool_open = !self.metadata.is_busy()
                            && !matches!(self.metadata.phase, MetadataPhase::PreviewingSave(_))
                            && !self.metadata.items.is_empty()
                            && self.view.tools.active_tool.is_some();
                        keyboard::region(ui, Region::ExecBar, |ui| {
                            metadata_tools::show_action_bar(
                                ui,
                                &self.metadata,
                                meta_totals,
                                meta_wav_count,
                                run.locked(),
                                metadata_tool_open,
                                &mut actions,
                            );
                        });
                    });

                // Continuous 3 px `warning` vertical left accent line along the entire Tag Edit
                // workspace edge so every state/screenshot unmistakably reads as Direct Edit (AC8b).
                let rail_rect = Rect::from_min_max(
                    pos2(band_rect.left(), band_rect.top()),
                    pos2(band_rect.left() + 3.0, ws_resp.response.rect.bottom()),
                );
                ui.painter()
                    .rect_filled(rail_rect, theme::RADIUS_NONE, p.warning);
            }
        }

        if self.view.keys_open {
            keyboard::show_keys_dialog(ui.ctx(), &mut self.view.keys_open);
        }

        // Preset save/manage modal
        if self.view.preset_modal_open {
            show_preset_modal(
                ui.ctx(),
                &self.presets,
                &mut self.view.preset_save_name,
                &mut self.view.preset_save_desc,
                &self.view.preset_notice,
                &mut self.view.preset_modal_open,
                &mut actions,
            );
        }

        for action in actions {
            self.handle(action, ui.ctx(), frame);
        }
        // Sync live sidebar silence/fade adjustments into virtual preview immediately (0 ms latency).
        self.sync_playback_normalize_settings();
        self.flush_playback_volume_preference(ui.ctx());
    }
}

/// Convert workspace central area (v2 §2.1–§2.7):
/// - `Phase::Ready`: in-place confirmation view (optional read-only Detail Settings drawer).
/// - `ConvertViewMode::ConvertFocus` (default): Left `変換設定パネル` (wide) + Right Empty/Track Sheet
///   (conversion columns only, A22) + foreground drawers for Detail Settings / Completed Row Report
///   (and full Settings drawer on narrow `< 900 pt`).
/// - `ConvertViewMode::TagAdjust`: Track Sheet with tag columns/tools + 320 px right tag inspector.
#[allow(clippy::too_many_arguments)]
fn convert_workspace(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &mut Settings,
    playback: &PlaybackSession,
    view: &mut ViewState,
    run: Run,
    hovering: bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    ui.spacing_mut().item_spacing.y = 0.0;

    let is_empty = session.files.is_empty();
    let is_ready = matches!(session.phase, Phase::Ready(_));
    let total_w = ui.available_width();
    let room_h = ui.available_height();
    let total_h = room_h.max(0.0);
    let wide = total_w >= RESPONSIVE_INSPECTOR_BREAKPOINT;
    let dock_h = playback_bar::dock_height(ui.ctx(), playback);

    // 1. Ready confirmation view replaces the workspace in place (optional preview; v2 §2.7, A22).
    if let Phase::Ready(plan) = &session.phase {
        if let Some(notice) = view.convert_notice.clone() {
            if queue::notice_band(ui, &notice.message, notice.tone, Some("通知を閉じる")) {
                view.convert_notice = None;
            }
        }
        if let Some(notice) = view.preset_notice.clone() {
            if queue::notice_band(
                ui,
                &notice,
                NoticeTone::Info,
                Some("プリセット通知を閉じる"),
            ) {
                view.preset_notice = None;
            }
        }
        let avail_after_notices = ui.available_height().max(0.0);
        let body_h = (avail_after_notices - dock_h).max(0.0);
        let mut readonly_settings = plan.settings.clone();
        if view.advanced_open && wide {
            let sheet_w = (total_w - INSPECTOR_WIDTH - 1.0).max(320.0);
            let split_top = ui.cursor().top();
            let split_left = ui.cursor().left();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.allocate_ui_with_layout(
                    vec2(sheet_w, body_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(sheet_w);
                        ui.set_min_height(body_h);
                        ui.set_max_height(body_h);
                        keyboard::region(ui, Region::Table, |ui| {
                            confirm::show_convert_confirm_view(
                                ui,
                                session,
                                rows,
                                plan,
                                playback,
                                &mut view.advanced_open,
                                &mut view.confirm,
                                actions,
                            );
                        });
                    },
                );
                let divider_x = split_left + sheet_w;
                theme::vline_hair(
                    ui,
                    divider_x,
                    egui::Rangef::new(split_top, split_top + body_h),
                    p.line_hair,
                );
                ui.add_space(1.0);
                ui.allocate_ui_with_layout(
                    vec2(INSPECTOR_WIDTH, body_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(INSPECTOR_WIDTH);
                        ui.set_min_height(body_h);
                        ui.set_max_height(body_h);
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        Frame::new()
                            .fill(p.bg_surface)
                            .inner_margin(Margin::same(theme::SPACE_4 as i8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.set_min_height((body_h - theme::SPACE_8).max(0.0));
                                keyboard::region(ui, Region::Inspector, |ui| {
                                    settings::show_advanced_panel(
                                        ui,
                                        &mut readonly_settings,
                                        run,
                                        &mut view.advanced_open,
                                    );
                                });
                            });
                    },
                );
            });
        } else {
            let area_rect = Rect::from_min_size(ui.cursor().min, vec2(total_w, body_h));
            fixed_body(ui, vec2(total_w, body_h), |ui| {
                keyboard::region(ui, Region::Table, |ui| {
                    confirm::show_convert_confirm_view(
                        ui,
                        session,
                        rows,
                        plan,
                        playback,
                        &mut view.advanced_open,
                        &mut view.confirm,
                        actions,
                    );
                });
            });
            if view.advanced_open {
                let drawer_w = narrow_inspector_width(total_w);
                let bottom = area_rect.top() + body_h;
                let top = if body_h < NARROW_OVERLAY_MIN_HEIGHT {
                    view.header_bottom
                } else {
                    area_rect.top()
                };
                let overlay_h = (bottom - top).max(160.0);
                let overlay_left = (area_rect.right() - drawer_w).floor().max(0.0);
                let overlay =
                    Rect::from_min_size(pos2(overlay_left, top), vec2(drawer_w, overlay_h));
                egui::Area::new(Id::unique("convert-narrow-inspector-overlay"))
                    .fixed_pos(overlay.min)
                    .default_size(overlay.size())
                    .constrain(false)
                    .order(Order::Foreground)
                    .show(ui.ctx(), |ui| {
                        ui.set_clip_rect(overlay);
                        ui.set_min_size(overlay.size());
                        ui.set_max_size(overlay.size());
                        let inner_w = (drawer_w - theme::SPACE_8).max(120.0);
                        let inner_h = (overlay.height() - theme::SPACE_8).max(0.0);
                        let resp = Frame::new()
                            .fill(p.bg_overlay)
                            .inner_margin(Margin::same(theme::SPACE_4 as i8))
                            .show(ui, |ui| {
                                ui.set_width(inner_w);
                                ui.set_max_width(inner_w);
                                ui.set_min_height(inner_h);
                                ui.set_max_height(inner_h);
                                keyboard::region(ui, Region::Inspector, |ui| {
                                    settings::show_advanced_panel(
                                        ui,
                                        &mut readonly_settings,
                                        run,
                                        &mut view.advanced_open,
                                    );
                                });
                            })
                            .response
                            .rect;
                        theme::vline_hair(ui, resp.left(), resp.y_range(), p.line_control);
                    });
            }
        }
        if dock_h > 0.0 {
            playback_bar::show_playback_dock(ui, playback, &plan.settings, total_w, actions);
        }
        return;
    }

    let name_problems: HashMap<EntryId, OutputNameError> =
        queue::output_name_problems(ui.ctx(), session, settings)
            .iter()
            .copied()
            .collect();

    // 2. Default 2-pane ConvertFocus mode (Left Settings Panel + Right Empty/Track Sheet; v2 §2.1)
    if view.convert_mode == ConvertViewMode::ConvertFocus {
        let advanced_before = view.advanced_open;
        let detail_before = view.convert_detail_open;
        let area_rect = Rect::from_min_size(ui.cursor().min, vec2(total_w, total_h));
        let short_viewport = ui.ctx().content_rect().height() <= 400.0;
        let has_rules = !session.rules().is_empty() || session.output_name_template().is_some();
        let notice_count =
            usize::from(view.convert_notice.is_some()) + usize::from(view.preset_notice.is_some());
        let notice_v_margin = if short_viewport {
            theme::SPACE_1
        } else {
            theme::SPACE_2
        };
        let notice_h = theme::CONTROL_HEIGHT + 2.0 * notice_v_margin;
        let toolbar_h = theme::CONTROL_HEIGHT + 2.0 * theme::SPACE_1;
        let has_completion_band = queue::shows_run_summary_band(session, run);
        let completion_h = if !has_completion_band {
            0.0
        } else if short_viewport {
            44.0
        } else {
            60.0
        };
        let sheet_min_h = toolbar_h
            + completion_h
            + if has_rules { toolbar_h } else { 0.0 }
            + theme::TABLE_HEADER_HEIGHT
            + theme::table_header_body_gap(ui.ctx())
            + theme::TABLE_ROW_HEIGHT;
        let fold_notices_into_sheet = !is_empty
            && notice_count > 0
            && (notice_count as f32 * notice_h + sheet_min_h + dock_h > total_h);

        let show_right_pane = |ui: &mut Ui,
                               pane_w: f32,
                               pane_h: f32,
                               dock_w: f32,
                               view: &mut ViewState,
                               settings: &mut Settings,
                               actions: &mut Vec<Action>| {
            ui.set_width(pane_w);
            ui.set_min_height(pane_h);
            ui.set_max_height(pane_h);
            ui.spacing_mut().item_spacing.y = 0.0;
            let content_h = (pane_h - dock_h).max(0.0);
            fixed_body(ui, vec2(pane_w, content_h), |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if !fold_notices_into_sheet {
                    if let Some(notice) = view.convert_notice.clone() {
                        if queue::notice_band(
                            ui,
                            &notice.message,
                            notice.tone,
                            Some("通知を閉じる"),
                        ) {
                            view.convert_notice = None;
                        }
                    }
                    if let Some(notice) = view.preset_notice.clone() {
                        if queue::notice_band(
                            ui,
                            &notice,
                            NoticeTone::Info,
                            Some("プリセット通知を閉じる"),
                        ) {
                            view.preset_notice = None;
                        }
                    }
                }
                if is_empty {
                    keyboard::region(ui, Region::Table, |ui| {
                        queue::show_empty_state(ui, session, settings, run, hovering, actions);
                    });
                } else {
                    let folded_convert = fold_notices_into_sheet
                        .then(|| view.convert_notice.clone())
                        .flatten();
                    let folded_preset = fold_notices_into_sheet
                        .then(|| view.preset_notice.clone())
                        .flatten();
                    let sheet = queue::SheetExtras {
                        preview: None,
                        name_problems: &name_problems,
                        convert_notice: folded_convert.as_ref().map(ConvertNotice::as_pair),
                        preset_notice: folded_preset.as_deref(),
                    };
                    queue::show_track_sheet(
                        ui,
                        session,
                        rows,
                        settings,
                        playback,
                        run,
                        wide,
                        ConvertViewMode::ConvertFocus,
                        &mut view.convert_narrow_inspector_open,
                        hovering,
                        &mut view.convert_table,
                        &mut view.convert_tools,
                        &sheet,
                        &mut view.inspector.textures,
                        &view.artwork_previews,
                        actions,
                    );
                }
            });
            if dock_h > 0.0 {
                playback_bar::show_playback_dock(ui, playback, settings, dock_w, actions);
            }
        };

        if wide {
            let left_w = if total_w >= SETTINGS_PANEL_WIDE_BREAKPOINT {
                SETTINGS_PANEL_WIDTH
            } else {
                SETTINGS_PANEL_COMPACT_WIDTH
            };
            let right_w = (total_w - left_w - 1.0).max(320.0);
            let right_drawer_open = view.advanced_open || view.convert_detail_open;
            let empty_exposed_w = right_w - INSPECTOR_WIDTH;
            let reflow_empty_for_drawer = is_empty && right_drawer_open && empty_exposed_w >= 328.0;
            let dim_empty_behind_drawer = is_empty && right_drawer_open && !reflow_empty_for_drawer;
            let right_content_w = if reflow_empty_for_drawer {
                empty_exposed_w
            } else {
                right_w
            };
            // Design §2.1 & §7.1 #4 (H7): shrink dock right edge by INSPECTOR_WIDTH while the
            // right foreground drawer (Detail Settings / Completed Detail) is open.
            let right_dock_w = if right_drawer_open {
                (right_w - INSPECTOR_WIDTH).max(240.0)
            } else {
                right_w
            };
            let split_top = ui.cursor().top();
            let split_left = ui.cursor().left();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                // Left Pane: Conversion Settings Panel (344 pt at >= 960 pt, 320 pt at 900..960 pt)
                ui.allocate_ui_with_layout(
                    vec2(left_w, total_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(left_w);
                        ui.set_min_height(total_h);
                        ui.set_max_height(total_h);
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        Frame::new()
                            .fill(p.bg_surface)
                            .inner_margin(Margin {
                                left: theme::SPACE_4 as i8,
                                right: theme::SPACE_4 as i8,
                                top: theme::SPACE_3 as i8,
                                bottom: theme::SPACE_1 as i8,
                            })
                            .show(ui, |ui| {
                                ui.set_width(left_w - theme::SPACE_8);
                                let v_pad = theme::SPACE_3 + theme::SPACE_1;
                                ui.set_min_height((total_h - v_pad).max(0.0));
                                ui.set_max_height((total_h - v_pad).max(0.0));
                                keyboard::region(ui, Region::Settings, |ui| {
                                    settings::show_convert_settings_panel(
                                        ui,
                                        session,
                                        settings,
                                        run,
                                        &mut view.advanced_open,
                                        None,
                                        &mut view.format_guard_hint,
                                        actions,
                                    );
                                });
                            });
                    },
                );

                // Crisp 1 px vertical divider
                theme::vline_hair(
                    ui,
                    split_left + left_w,
                    egui::Rangef::new(split_top, split_top + total_h),
                    p.line_hair,
                );
                ui.add_space(1.0);

                // Right Pane: Empty State or Conversion-only Track Sheet
                // When empty and a right drawer is open, reflow into the exposed width if wide enough
                // (>= 328 pt: V6/V9/V10) or dim the occluded empty canvas on tighter wide viewports (V5/V7).
                let right_resp = ui.allocate_ui_with_layout(
                    vec2(right_content_w, total_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        show_right_pane(
                            ui,
                            right_content_w,
                            total_h,
                            right_dock_w,
                            view,
                            settings,
                            actions,
                        );
                    },
                );
                if dim_empty_behind_drawer {
                    ui.painter().rect_filled(
                        Rect::from_min_size(right_resp.response.rect.min, vec2(right_w, total_h)),
                        theme::RADIUS_NONE,
                        p.scrim,
                    );
                }
            });

            // Right-side foreground overlay for Detail Settings or Completed Row Report
            if view.advanced_open || view.convert_detail_open {
                let drawer_w = INSPECTOR_WIDTH;
                let overlay_h = total_h.max(160.0);
                let overlay_left = (area_rect.right() - drawer_w).floor().max(0.0);
                let overlay = Rect::from_min_size(
                    pos2(overlay_left, area_rect.top()),
                    vec2(drawer_w, overlay_h),
                );
                egui::Area::new(Id::unique("convert-focus-right-drawer"))
                    .fixed_pos(overlay.min)
                    .default_size(overlay.size())
                    .constrain(false)
                    .order(Order::Foreground)
                    .show(ui.ctx(), |ui| {
                        ui.set_clip_rect(overlay);
                        ui.set_min_size(overlay.size());
                        ui.set_max_size(overlay.size());
                        let inner_w = (drawer_w - theme::SPACE_8).max(120.0);
                        let inner_h = (overlay.height() - theme::SPACE_8).max(0.0);
                        let resp = Frame::new()
                            .fill(p.bg_overlay)
                            .inner_margin(Margin::same(theme::SPACE_4 as i8))
                            .show(ui, |ui| {
                                ui.set_width(inner_w);
                                ui.set_max_width(inner_w);
                                ui.set_min_height(inner_h);
                                ui.set_max_height(inner_h);
                                keyboard::region(ui, Region::Inspector, |ui| {
                                    if view.advanced_open {
                                        settings::show_advanced_panel(
                                            ui,
                                            settings,
                                            run,
                                            &mut view.advanced_open,
                                        );
                                    } else {
                                        convert_inspector::show_convert_detail_drawer(
                                            ui,
                                            session,
                                            rows,
                                            playback,
                                            run,
                                            &mut view.convert_detail_open,
                                            actions,
                                        );
                                    }
                                });
                            })
                            .response
                            .rect;
                        theme::vline_hair(ui, resp.left(), resp.y_range(), p.line_control);
                    });
            }
        } else {
            // Narrow ConvertFocus (< 900 pt): full-width sheet/empty + foreground settings/detail drawer
            let narrow_drawer_open =
                view.convert_narrow_settings_open || view.advanced_open || view.convert_detail_open;
            let narrow_pane_resp = ui.allocate_ui_with_layout(
                vec2(total_w, total_h),
                Layout::top_down(Align::Min),
                |ui| {
                    show_right_pane(ui, total_w, total_h, total_w, view, settings, actions);
                },
            );
            if is_empty && narrow_drawer_open {
                ui.painter().rect_filled(
                    narrow_pane_resp.response.rect,
                    theme::RADIUS_NONE,
                    p.scrim,
                );
            }

            if narrow_drawer_open {
                let right_floor = area_rect.right().floor();
                let drawer_w =
                    theme::round_down_grid(SETTINGS_PANEL_WIDTH.min(right_floor - theme::SPACE_6))
                        .max(280.0);
                // End above the playback dock when open so playback controls remain unoccluded (H7).
                let avail_room_h = if dock_h > 0.0 {
                    (room_h - dock_h).max(160.0).min(room_h)
                } else {
                    room_h
                };
                let bottom = area_rect.top() + avail_room_h;
                let top = if avail_room_h < NARROW_OVERLAY_MIN_HEIGHT {
                    view.header_bottom
                } else {
                    area_rect.top()
                };
                let overlay_h = (bottom - top).max(160.0);
                let overlay_left = (right_floor - drawer_w).max(0.0);
                let overlay =
                    Rect::from_min_size(pos2(overlay_left, top), vec2(drawer_w, overlay_h));
                egui::Area::new(Id::unique("convert-narrow-settings-overlay"))
                    .fixed_pos(overlay.min)
                    .default_size(overlay.size())
                    .constrain(false)
                    .order(Order::Foreground)
                    .show(ui.ctx(), |ui| {
                        ui.set_clip_rect(overlay);
                        ui.set_min_size(overlay.size());
                        ui.set_max_size(overlay.size());
                        let inner_w = (drawer_w - theme::SPACE_8).max(120.0);
                        let inner_h = (overlay.height() - theme::SPACE_6).max(0.0);
                        let resp = Frame::new()
                            .fill(p.bg_overlay)
                            .inner_margin(Margin::symmetric(
                                theme::SPACE_4 as i8,
                                theme::SPACE_3 as i8,
                            ))
                            .show(ui, |ui| {
                                ui.set_width(inner_w);
                                ui.set_max_width(inner_w);
                                ui.set_min_height(inner_h);
                                ui.set_max_height(inner_h);
                                if view.advanced_open {
                                    keyboard::region(ui, Region::Inspector, |ui| {
                                        settings::show_advanced_panel(
                                            ui,
                                            settings,
                                            run,
                                            &mut view.advanced_open,
                                        );
                                    });
                                } else if view.convert_detail_open {
                                    keyboard::region(ui, Region::Inspector, |ui| {
                                        convert_inspector::show_convert_detail_drawer(
                                            ui,
                                            session,
                                            rows,
                                            playback,
                                            run,
                                            &mut view.convert_detail_open,
                                            actions,
                                        );
                                    });
                                } else {
                                    keyboard::region(ui, Region::Settings, |ui| {
                                        settings::show_convert_settings_panel(
                                            ui,
                                            session,
                                            settings,
                                            run,
                                            &mut view.advanced_open,
                                            Some(&mut view.convert_narrow_settings_open),
                                            &mut view.format_guard_hint,
                                            actions,
                                        );
                                    });
                                }
                            })
                            .response
                            .rect;
                        theme::vline_hair(ui, resp.left(), resp.y_range(), p.line_control);
                    });
            }
        }

        if view.advanced_open && !advanced_before {
            view.convert_detail_open = false;
        } else if view.convert_detail_open && !detail_before {
            view.advanced_open = false;
        }
        return;
    }

    // 3. Expanded TagAdjust mode (on-demand via 「タグも整える」; v2 §2.1 #4, §2.6)
    let short_viewport = ui.ctx().content_rect().height() <= 400.0;
    let has_other_bands = queue::is_ogg_tags_disabled(settings)
        || !session.rules().is_empty()
        || session.output_name_template().is_some();
    let notice_count =
        usize::from(view.convert_notice.is_some()) + usize::from(view.preset_notice.is_some());
    let notice_v_margin = if short_viewport {
        theme::SPACE_1
    } else {
        theme::SPACE_2
    };
    let notice_h = theme::CONTROL_HEIGHT + 2.0 * notice_v_margin;
    let toolbar_h = theme::CONTROL_HEIGHT + 2.0 * theme::SPACE_1;
    let sheet_bands_min_h = if has_other_bands { toolbar_h } else { 0.0 };
    let sheet_min_h = toolbar_h
        + theme::TABLE_HEADER_HEIGHT
        + theme::table_header_body_gap(ui.ctx())
        + theme::TABLE_ROW_HEIGHT;
    let fold_notices_into_sheet = !is_empty
        && !is_ready
        && notice_count > 0
        && (notice_count as f32 * notice_h + sheet_bands_min_h + sheet_min_h + dock_h
            > ui.available_height());

    if !fold_notices_into_sheet {
        if let Some(notice) = view.convert_notice.clone() {
            if queue::notice_band(ui, &notice.message, notice.tone, Some("通知を閉じる")) {
                view.convert_notice = None;
            }
        }
        if let Some(notice) = view.preset_notice.clone() {
            if queue::notice_band(
                ui,
                &notice,
                NoticeTone::Info,
                Some("プリセット通知を閉じる"),
            ) {
                view.preset_notice = None;
            }
        }
    }

    let total_w = ui.available_width();
    let room_h = ui.available_height();
    let total_h = room_h.max(0.0);
    let wide = total_w >= RESPONSIVE_INSPECTOR_BREAKPOINT;

    let tool_before = view.convert_tools.active_tool;
    let advanced_before = view.advanced_open;
    let open_tool = tool_before.filter(|_| !run.locked() && !is_empty);
    let cached = view.convert_preview.take();
    let preview = open_tool.map(|kind| {
        let key = (
            session.revision(),
            format!("{kind:?}{:?}{:?}", settings, view.convert_tools),
        );
        let preview = match cached {
            Some((cached_key, preview)) if cached_key == key => preview,
            _ => tools::convert_preview(session, rows, settings, kind, &view.convert_tools),
        };
        (key, preview)
    });
    let (preview_key, preview) = preview.unzip();
    let folded_convert_notice = fold_notices_into_sheet
        .then(|| view.convert_notice.clone())
        .flatten();
    let folded_preset_notice = fold_notices_into_sheet
        .then(|| view.preset_notice.clone())
        .flatten();
    let sheet = queue::SheetExtras {
        preview: preview.as_ref(),
        name_problems: &name_problems,
        convert_notice: folded_convert_notice.as_ref().map(ConvertNotice::as_pair),
        preset_notice: folded_preset_notice.as_deref(),
    };

    let selected_editable_track = open_tool.is_none()
        && !view.advanced_open
        && rows
            .iter()
            .any(|row| row.editable && session.selection.contains(row.id));

    if wide {
        let sheet_w = (total_w - INSPECTOR_WIDTH - 1.0).max(320.0);
        let sheet_body_h = (total_h - dock_h).max(0.0);
        let split_top = ui.cursor().top();
        let split_left = ui.cursor().left();
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.allocate_ui_with_layout(
                vec2(sheet_w, total_h),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(sheet_w);
                    ui.set_min_height(total_h);
                    ui.set_max_height(total_h);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    fixed_body(ui, vec2(sheet_w, sheet_body_h), |ui| {
                        queue::show_track_sheet(
                            ui,
                            session,
                            rows,
                            settings,
                            playback,
                            run,
                            wide,
                            ConvertViewMode::TagAdjust,
                            &mut view.convert_narrow_inspector_open,
                            hovering,
                            &mut view.convert_table,
                            &mut view.convert_tools,
                            &sheet,
                            &mut view.inspector.textures,
                            &view.artwork_previews,
                            actions,
                        );
                    });
                    if dock_h > 0.0 {
                        playback_bar::show_playback_dock(ui, playback, settings, sheet_w, actions);
                    }
                },
            );

            let divider_x = split_left + sheet_w;
            theme::vline_hair(
                ui,
                divider_x,
                egui::Rangef::new(split_top, split_top + total_h),
                p.line_hair,
            );
            ui.add_space(1.0);

            ui.allocate_ui_with_layout(
                vec2(INSPECTOR_WIDTH, total_h),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(INSPECTOR_WIDTH);
                    ui.set_min_height(total_h);
                    ui.set_max_height(total_h);
                    ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                    let slot_rect = Frame::new()
                        .fill(p.bg_surface)
                        .inner_margin(Margin::same(theme::SPACE_4 as i8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.set_min_height((total_h - theme::SPACE_8).max(0.0));
                            convert_side_panel(
                                ui,
                                session,
                                rows,
                                settings,
                                playback,
                                view,
                                run,
                                wide,
                                open_tool.zip(preview.as_ref()),
                                actions,
                            );
                        })
                        .response
                        .rect;
                    // §2.6 #2: light up a 3 px `signal` left accent bar when editing selected track(s).
                    if selected_editable_track {
                        ui.painter().rect_filled(
                            Rect::from_min_max(
                                slot_rect.left_top(),
                                pos2(slot_rect.left() + 3.0, slot_rect.bottom()),
                            ),
                            theme::RADIUS_NONE,
                            p.signal,
                        );
                    }
                },
            );
        });
    } else {
        let area_rect = Rect::from_min_size(ui.cursor().min, vec2(total_w, total_h));
        let sheet_body_h = (total_h - dock_h).max(0.0);
        ui.allocate_ui_with_layout(vec2(total_w, total_h), Layout::top_down(Align::Min), |ui| {
            ui.set_width(total_w);
            ui.set_min_height(total_h);
            ui.set_max_height(total_h);
            ui.spacing_mut().item_spacing.y = 0.0;
            fixed_body(ui, vec2(total_w, sheet_body_h), |ui| {
                queue::show_track_sheet(
                    ui,
                    session,
                    rows,
                    settings,
                    playback,
                    run,
                    wide,
                    ConvertViewMode::TagAdjust,
                    &mut view.convert_narrow_inspector_open,
                    hovering,
                    &mut view.convert_table,
                    &mut view.convert_tools,
                    &sheet,
                    &mut view.inspector.textures,
                    &view.artwork_previews,
                    actions,
                );
            });
            if dock_h > 0.0 {
                playback_bar::show_playback_dock(ui, playback, settings, total_w, actions);
            }
        });

        if open_tool.is_some() || view.advanced_open || view.convert_narrow_inspector_open {
            let drawer_w = narrow_inspector_width(total_w);
            let avail_room_h = if dock_h > 0.0 {
                (room_h - dock_h).max(160.0).min(room_h)
            } else {
                room_h
            };
            let bottom = area_rect.top() + avail_room_h;
            let top = if avail_room_h < NARROW_OVERLAY_MIN_HEIGHT {
                view.header_bottom
            } else {
                area_rect.top()
            };
            let overlay_h = (bottom - top).max(160.0);
            let overlay_left = (area_rect.right() - drawer_w).floor().max(0.0);
            let overlay = Rect::from_min_size(pos2(overlay_left, top), vec2(drawer_w, overlay_h));
            egui::Area::new(Id::unique("convert-narrow-inspector-overlay"))
                .fixed_pos(overlay.min)
                .order(Order::Foreground)
                .show(ui.ctx(), |ui| {
                    ui.set_clip_rect(overlay);
                    let inner_h = (overlay.height() - theme::SPACE_8).max(0.0);
                    let resp = Frame::new()
                        .fill(p.bg_overlay)
                        .inner_margin(Margin::same(theme::SPACE_4 as i8))
                        .show(ui, |ui| {
                            ui.set_width(drawer_w - theme::SPACE_8);
                            ui.set_min_height(inner_h);
                            ui.set_max_height(inner_h);
                            convert_side_panel(
                                ui,
                                session,
                                rows,
                                settings,
                                playback,
                                view,
                                run,
                                wide,
                                open_tool.zip(preview.as_ref()),
                                actions,
                            );
                        })
                        .response
                        .rect;
                    if selected_editable_track {
                        ui.painter().rect_filled(
                            Rect::from_min_max(
                                resp.left_top(),
                                pos2(resp.left() + 3.0, resp.bottom()),
                            ),
                            theme::RADIUS_NONE,
                            p.signal,
                        );
                    } else {
                        theme::vline_hair(ui, resp.left(), resp.y_range(), p.line_control);
                    }
                });
        }
    }

    let tool_now = view.convert_tools.active_tool;
    if tool_now.is_some() && tool_now != tool_before {
        view.advanced_open = false;
    } else if view.advanced_open && !advanced_before {
        view.convert_tools.active_tool = None;
    }
    view.convert_preview = preview_key.zip(preview);
}

impl App {
    /// The Tag Edit workspace on Convert's skeleton (§3 原則 3, §4.2): notices, then
    /// the sheet with its toolbar on the left and the 320 px inspector slot on the
    /// right, which opens over the sheet below 900 px.
    fn metadata_body(&mut self, ui: &mut Ui, hovering: bool, actions: &mut Vec<Action>) {
        let p = theme::palette(ui.ctx());
        ui.spacing_mut().item_spacing.y = 0.0;
        let busy = self.metadata.is_busy();
        let visible = self
            .view
            .metadata_cache
            .as_ref()
            .filter(|c| c.revision == self.metadata.revision())
            .map(|c| c.visible.clone())
            .unwrap_or_else(|| self.metadata.visible_indices());

        let dock_h = playback_bar::dock_height(ui.ctx(), &self.playback);
        let has_notice = self.metadata.last_error.is_some()
            || self.metadata.last_notice.is_some()
            || !self.metadata.issues.is_empty();
        if has_notice {
            // Keep table toolbar + column header + first row + playback dock always visible
            // above the execution bar even when notices stack on short viewports like V4 (R5).
            let single_bar_h = theme::CONTROL_HEIGHT + 2.0 * theme::SPACE_1;
            let toolbar_h = if ui.available_width() < 560.0 {
                2.0 * theme::CONTROL_HEIGHT + 3.0 * theme::SPACE_1
            } else {
                single_bar_h
            };
            let filter_h = if self.view.table.filter_shown(&self.metadata.filter) {
                single_bar_h
            } else {
                0.0
            };
            let sheet_min_h = if self.metadata.items.is_empty() {
                // Keep Tag Edit empty-state heading, picker buttons, and 14 px direct-edit note
                // (up to 2 wrapped lines × 24 pt = 48 pt; v3 §4.1, M3) visible above bar (B1).
                toolbar_h + 128.0 + dock_h
            } else {
                toolbar_h
                    + filter_h
                    + theme::TABLE_HEADER_HEIGHT
                    + theme::table_header_body_gap(ui.ctx())
                    + theme::TABLE_ROW_HEIGHT
                    + dock_h
            };
            let notice_room = (ui.available_height() - sheet_min_h).max(0.0);
            if notice_room < 140.0 {
                let max_h = theme::round_down_grid(notice_room).max(theme::CONTROL_HEIGHT);
                ui.scope(|ui| {
                    ui.spacing_mut().scroll = theme::sheet_scroll_style();
                    let area = egui::ScrollArea::vertical()
                        .id_salt("metadata-notices-band")
                        .auto_shrink([false, true])
                        .min_scrolled_height(theme::CONTROL_HEIGHT.min(max_h))
                        .max_height(max_h);
                    theme::show_following_focus(area, ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        metadata_notices(ui, &self.metadata, actions);
                    });
                });
            } else {
                metadata_notices(ui, &self.metadata, actions);
            }
        }

        let total_w = ui.available_width();
        let room_h = ui.available_height();
        let total_h = room_h.max(0.0);
        let wide = total_w >= RESPONSIVE_INSPECTOR_BREAKPOINT;

        // The open tool's results go into the table (§4.6), so they are worked out first.
        let open_tool = self
            .view
            .tools
            .active_tool
            .filter(|_| !busy && !self.metadata.items.is_empty());
        let targets = tools::metadata_targets(
            &self.metadata.items,
            self.metadata.selected_entries_in_visible(&visible),
            &visible,
        );
        // Cache the tool preview by `(metadata.revision(), tool form)` just like
        // Convert mode so open tools do not clone artwork snapshots every frame (B9).
        let cached_preview = self.view.metadata_preview.take();
        let preview = open_tool.map(|kind| {
            let key = (
                self.metadata.revision(),
                format!("{kind:?}{:?}", self.view.tools),
            );
            let preview = match cached_preview {
                Some((cached_key, preview)) if cached_key == key => preview,
                _ => tools::metadata_preview(&targets, kind, &self.view.tools),
            };
            (key, preview)
        });
        let (preview_key, preview) = preview.unzip();
        let scope_label = if self.metadata.selection.is_empty() {
            format!("表示中の {} 曲", targets.len())
        } else {
            format!("選択した {} 曲", targets.len())
        };
        let context = tools::PanelContext {
            workspace: Workspace::TagEdit,
            scope_label,
            paths: targets.iter().map(|entry| entry.path.as_path()).collect(),
            enabled: !busy,
            destination: None,
        };
        let mut outcome = tools::PanelOutcome::default();

        let sheet = |ui: &mut Ui,
                     view: &mut ViewState,
                     metadata: &MetadataSession,
                     playback: &PlaybackSession,
                     actions: &mut Vec<Action>| {
            ui.spacing_mut().item_spacing.y = 0.0;
            metadata_table::show_toolbar(
                ui,
                metadata,
                &mut view.table,
                &mut view.tools,
                &mut view.metadata_inspector_open,
                wide,
                visible.len(),
                actions,
            );
            if view.table.filter_shown(&metadata.filter) {
                let room = ui.available_height()
                    - theme::TABLE_HEADER_HEIGHT
                    - theme::table_header_body_gap(ui.ctx())
                    - theme::TABLE_ROW_HEIGHT;
                let band_height = theme::CONTROL_HEIGHT + 2.0 * theme::SPACE_1;
                let max_h = theme::round_down_grid(room)
                    .max(band_height.min(room.max(0.0)))
                    .max(theme::CONTROL_HEIGHT);
                ui.scope(|ui| {
                    ui.spacing_mut().scroll = theme::sheet_scroll_style();
                    let area = egui::ScrollArea::vertical()
                        .id_salt("metadata-filter-band")
                        .auto_shrink([false, true])
                        .min_scrolled_height(band_height.min(max_h))
                        .max_height(max_h);
                    theme::show_following_focus(area, ui, |ui| {
                        metadata_table::show_filter_bar(ui, metadata, &mut view.table, actions);
                    });
                });
            }
            metadata_table::show_metadata_table(
                ui,
                metadata,
                playback,
                &visible,
                hovering,
                &mut view.table,
                &mut view.inspector.textures,
                preview.as_ref(),
                !wide,
                actions,
            );
        };

        let sheet_body_h = (total_h - dock_h).max(0.0);

        if wide {
            let sheet_w = (total_w - INSPECTOR_WIDTH - 1.0).max(320.0);
            let split_top = ui.cursor().top();
            let split_left = ui.cursor().left();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.allocate_ui_with_layout(
                    vec2(sheet_w, total_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(sheet_w);
                        ui.set_min_height(total_h);
                        ui.set_max_height(total_h);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        fixed_body(ui, vec2(sheet_w, sheet_body_h), |ui| {
                            sheet(ui, &mut self.view, &self.metadata, &self.playback, actions);
                        });
                        if dock_h > 0.0 {
                            playback_bar::show_playback_dock(
                                ui,
                                &self.playback,
                                &self.settings,
                                sheet_w,
                                actions,
                            );
                        }
                    },
                );
                // Crisp 1 px vertical divider
                theme::vline_hair(
                    ui,
                    split_left + sheet_w,
                    egui::Rangef::new(split_top, split_top + total_h),
                    p.line_hair,
                );
                ui.add_space(1.0);
                // Right pane: the 320 px inspector slot, flat, with no outer frame (C1).
                ui.allocate_ui_with_layout(
                    vec2(INSPECTOR_WIDTH, total_h),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(INSPECTOR_WIDTH);
                        ui.set_min_height(total_h);
                        ui.set_max_height(total_h);
                        // The panes sit flush; the inspector's own parts keep the grid's gap (§5.5).
                        ui.spacing_mut().item_spacing.x = theme::SPACE_2;
                        Frame::new()
                            .fill(p.bg_surface)
                            .inner_margin(Margin::same(theme::SPACE_4 as i8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.set_min_height(total_h - theme::SPACE_8);
                                outcome = metadata_side_panel(
                                    ui,
                                    &self.metadata,
                                    &self.playback,
                                    &mut self.view,
                                    open_tool.zip(preview.as_ref()),
                                    &context,
                                    wide,
                                    actions,
                                );
                            });
                    },
                );
            });
        } else {
            // Narrow (< 900 px): the sheet takes the full width above the playback dock, and
            // the inspector overlay ends above the dock so playback controls are never occluded (H7).
            let area_rect = Rect::from_min_size(ui.cursor().min, vec2(total_w, total_h));
            ui.allocate_ui_with_layout(
                vec2(total_w, total_h),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.set_width(total_w);
                    ui.set_min_height(total_h);
                    ui.set_max_height(total_h);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    fixed_body(ui, vec2(total_w, sheet_body_h), |ui| {
                        sheet(ui, &mut self.view, &self.metadata, &self.playback, actions);
                    });
                    if dock_h > 0.0 {
                        playback_bar::show_playback_dock(
                            ui,
                            &self.playback,
                            &self.settings,
                            total_w,
                            actions,
                        );
                    }
                },
            );
            if open_tool.is_some()
                || self.view.tools.history_open
                || self.view.metadata_inspector_open
            {
                let drawer_w = narrow_inspector_width(total_w);
                // Ends cleanly above the playback dock (or execution bar when stopped) so
                // playback controls stay reachable while the inspector drawer is open (H7).
                let bottom = area_rect.top() + (room_h - dock_h).max(160.0).min(room_h);
                let top = if room_h - dock_h < NARROW_OVERLAY_MIN_HEIGHT {
                    self.view.header_bottom
                } else {
                    area_rect.top()
                };
                let overlay_h = (bottom - top).max(160.0);
                let overlay = Rect::from_min_size(
                    pos2((area_rect.right() - drawer_w).floor().max(0.0), top),
                    vec2(drawer_w, overlay_h),
                );
                egui::Area::new(Id::unique("metadata-narrow-inspector-overlay"))
                    .fixed_pos(overlay.min)
                    .order(Order::Foreground)
                    .show(ui.ctx(), |ui| {
                        ui.set_clip_rect(overlay);
                        let inner_h = overlay.height() - theme::SPACE_8;
                        let resp = Frame::new()
                            .fill(p.bg_overlay)
                            .inner_margin(Margin::same(theme::SPACE_4 as i8))
                            .show(ui, |ui| {
                                ui.set_width(drawer_w - theme::SPACE_8);
                                ui.set_min_height(inner_h);
                                ui.set_max_height(inner_h);
                                outcome = metadata_side_panel(
                                    ui,
                                    &self.metadata,
                                    &self.playback,
                                    &mut self.view,
                                    open_tool.zip(preview.as_ref()),
                                    &context,
                                    wide,
                                    actions,
                                );
                            })
                            .response
                            .rect;
                        theme::vline_hair(ui, resp.left(), resp.y_range(), p.line_control);
                    });
            }
        }

        let description = open_tool.map_or("", |kind| kind.title(Workspace::TagEdit));
        if outcome.apply {
            match preview.and_then(|preview| preview.apply) {
                Some(tools::ToolApply::Stage(output)) => {
                    actions.push(Action::Metadata(MetadataCommand::StageActionResults {
                        output,
                        description: description.to_owned(),
                    }));
                }
                Some(tools::ToolApply::Renames(renames)) => {
                    actions.push(Action::Metadata(MetadataCommand::StageRenames {
                        renames,
                        description: description.to_owned(),
                    }));
                }
                _ => {}
            }
            self.view.tools.active_tool = None;
        } else {
            self.view.metadata_preview = preview_key.zip(preview);
        }
        if let Some((label, action)) = outcome.quick {
            let snapshots: Vec<_> = targets.iter().map(|entry| entry.draft_snapshot()).collect();
            if let Ok(output) = evaluate_actions(&snapshots, &[action]) {
                actions.push(Action::Metadata(MetadataCommand::StageActionResults {
                    output: Box::new(output),
                    description: label.to_owned(),
                }));
            }
        }
        if outcome.close {
            self.view.tools.active_tool = None;
        }
    }
}

/// What the Tag Edit inspector slot shows: the open tool, the save history, or
/// the inspector (§4.6), as Convert's slot shows a tool, the detail settings or
/// its inspector.
#[allow(clippy::too_many_arguments)]
fn metadata_side_panel(
    ui: &mut Ui,
    metadata: &MetadataSession,
    playback: &PlaybackSession,
    view: &mut ViewState,
    tool: Option<(ToolKind, &ToolPreview<MetadataEntryId>)>,
    context: &tools::PanelContext<'_>,
    wide: bool,
    actions: &mut Vec<Action>,
) -> tools::PanelOutcome {
    keyboard::region(ui, Region::Inspector, |ui| {
        fade_in_panel(
            ui,
            "tag-edit-inspector",
            (tool.map(|(kind, _)| kind), view.tools.history_open),
        );
        if let Some((kind, preview)) = tool {
            return tools::show_tool_panel(ui, kind, &mut view.tools, preview, context);
        }
        if view.tools.history_open {
            metadata_tools::show_history_panel(ui, metadata, &mut view.tools, actions);
        } else {
            metadata_inspector::show_metadata_inspector(
                ui,
                metadata,
                playback,
                &mut view.inspector,
                wide,
                &mut view.metadata_inspector_open,
                actions,
            );
        }
        tools::PanelOutcome::default()
    })
}

/// Tag Edit's notices over the workspace, in the band Convert uses (§6.5): a
/// failure or what the last action did, and the files that could not be added.
fn metadata_notices(ui: &mut Ui, metadata: &MetadataSession, actions: &mut Vec<Action>) {
    let shown = match (&metadata.last_error, &metadata.last_notice) {
        (Some(error), _) => Some((error, NoticeTone::Danger)),
        (None, Some(notice)) => Some((notice, NoticeTone::Info)),
        (None, None) => None,
    };
    if let Some((text, tone)) = shown {
        if queue::notice_band(ui, text, tone, Some("通知を閉じる")) {
            actions.push(Action::Metadata(MetadataCommand::DismissNotice));
        }
    }
    if let Some(first) = metadata.issues.first() {
        let message = if metadata.issues.len() == 1 {
            format!(
                "ファイルを追加できませんでした。{}\n{}",
                first.error.reason_ja(),
                first.name,
            )
        } else {
            format!(
                "{} 件を追加できませんでした。{}\n{}",
                metadata.issues.len(),
                first.error.reason_ja(),
                first.name,
            )
        };
        if queue::notice_band(
            ui,
            &message,
            NoticeTone::Warning,
            Some("スキップ通知を閉じる"),
        ) {
            actions.push(Action::Metadata(MetadataCommand::DismissIssues));
        }
    }
}

/// Live background execution status displayed in the top header across both workspaces (§4.3 #1).
#[derive(Debug, Clone)]
enum HeaderRunStatus {
    ConvertPlanning,
    ConvertRunning {
        done: usize,
        total: usize,
        stopping: bool,
    },
    /// Shown only on the Tag Edit tab when a background conversion finished (avoids duplicating
    /// the Convert execution bar; C10).
    ConvertFinished {
        succeeded: usize,
        failed: usize,
    },
    /// Shown only on the Convert tab when a background Tag Edit save is running.
    MetadataSaving {
        done: usize,
        total: usize,
        stopping: bool,
    },
}

fn resolve_header_run_status(
    session: &Session,
    metadata: &MetadataSession,
    mode: AppMode,
) -> Option<HeaderRunStatus> {
    match &session.phase {
        Phase::Running {
            progress,
            stop_requested,
            ..
        } => {
            return Some(HeaderRunStatus::ConvertRunning {
                done: progress.done,
                total: progress.total,
                stopping: *stop_requested,
            });
        }
        Phase::Planning { .. } => {
            return Some(HeaderRunStatus::ConvertPlanning);
        }
        Phase::Idle | Phase::Ready(_) => {}
    }

    if mode == AppMode::Convert {
        if let MetadataPhase::Saving {
            done,
            total,
            stop_requested,
        } = &metadata.phase
        {
            return Some(HeaderRunStatus::MetadataSaving {
                done: *done,
                total: *total,
                stopping: *stop_requested,
            });
        }
    }

    if mode == AppMode::Metadata {
        if let Some(summary) = &session.last_summary {
            if summary.total > 0 {
                return Some(HeaderRunStatus::ConvertFinished {
                    succeeded: summary.succeeded,
                    failed: summary.failed,
                });
            }
        }
    }

    None
}

/// Top header bar: brand icon + WAI-ARIA mode tabs + live execution status + preset/display menus (§4.2, §4.3 #1, §6.1).
#[allow(clippy::too_many_arguments)]
fn header(
    ui: &mut Ui,
    icons: &HeaderIcons,
    mode: AppMode,
    prefs: &theme::UiPreferences,
    dirty_metadata_files: usize,
    run_status: Option<&HeaderRunStatus>,
    presets: &[Preset],
    preset_disabled: bool,
    actions: &mut Vec<Action>,
) -> bool {
    let p = theme::palette(ui.ctx());
    let mut inline_status_shown = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;

        // Brand left. A narrow window (720 px at 150%) keeps only the icon, so the tabs and
        // the menus on the right never overlap; the title bar still names the app (B1).
        let full = ui.available_width() >= HEADER_TITLE_MIN_WIDTH;
        let icon = icons.for_scale(ui.ctx().pixels_per_point());
        ui.add(egui::Image::new((icon.id(), vec2(32.0, 32.0))));
        if full {
            ui.label(theme::text_heading(TITLE, p.text_primary));
        }

        // v3 §3.2: 24 pt (`GAP_SECTION`) between brand lockup and workspace tabs (8 pt item_spacing + 16 pt).
        ui.add_space(theme::GAP_SECTION - theme::GAP_RELATED);

        // Mode tabs (WAI-ARIA TabList with roving tabindex + Left/Right arrows)
        mode_tab_list(ui, mode, dirty_metadata_files, full, actions);

        // Live execution status visible across both workspaces (§4.3 #1)
        let right_reserve = if mode == AppMode::Convert {
            96.0
        } else {
            232.0
        };
        if let Some(status) = run_status {
            ui.add_space(theme::GAP_GROUP - theme::GAP_RELATED);
            let mid_budget = ui.available_width() - right_reserve;
            if mid_budget >= 64.0 {
                header_run_status_widget(ui, status, mode, mid_budget, actions);
                inline_status_shown = true;
            }
        } else if mode == AppMode::Convert && ui.available_width() - right_reserve >= 260.0 {
            ui.add_space(theme::GAP_GROUP - theme::GAP_RELATED);
            ui.label(theme::text_body(
                "変換：元のファイルは変更しません",
                p.text_secondary,
            ));
        }

        // Display menu & preset selector flush right (§4.2)
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_2;

            // "表示" menu housing theme selection + local-processing notice (replacing the removed footer; §4.2)
            let display_resp = button(ui, "表示", Tone::Neutral, true);
            ui.ctx().accesskit_node_builder(display_resp.id, |node| {
                node.set_label("表示設定");
            });
            egui::Popup::menu(&display_resp).show(|ui| {
                ui.set_min_width(224.0);
                // The note at the bottom wraps instead of widening the menu.
                ui.set_max_width(280.0);
                let note = egui::WidgetText::from(theme::text_body_wrap(
                    "処理はこの PC の中で行います。音声ファイルはアップロードされません。",
                    p.text_secondary,
                ))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Wrap),
                    ui.available_width(),
                    egui::TextStyle::Body,
                );
                // At 150% the menu is taller than a short window (B1): the choices scroll under
                // a visible bar, the note stays pinned below them, and the whole menu keeps a
                // step of air inside the window.
                let frame =
                    ui.spacing().menu_margin.sum().y + 2.0 * ui.visuals().window_stroke().width;
                let pinned = 2.0 * theme::SPACE_3 + ui.spacing().item_spacing.y + note.size().y;
                let choices_h =
                    ui.ctx().content_rect().height() - 2.0 * theme::SPACE_2 - frame - pinned;
                // ↓ moves focus through the menu; bring the newly focused item into view.
                let follow = |resp: &Response| {
                    if resp.gained_focus() {
                        resp.scroll_to_me(None);
                    }
                };
                ui.spacing_mut().scroll = theme::scroll_style();
                egui::ScrollArea::vertical()
                    .id_salt("display-menu")
                    .max_height(choices_h.max(theme::CONTROL_HEIGHT))
                    .show(ui, |ui| {
                        ui.label(theme::text_small("テーマ", p.text_tertiary));
                        for option in theme::ThemeMode::ALL {
                            let active = option == prefs.theme;
                            let item_text = if active {
                                format!("{}（選択中）", option.label())
                            } else {
                                option.label().to_owned()
                            };
                            let resp = menu_item_button(ui, &item_text, true);
                            ui.ctx().accesskit_node_builder(resp.id, |node| {
                                node.set_label(option.label());
                            });
                            follow(&resp);
                            if resp.clicked() && !active {
                                actions.push(Action::SetThemeMode(option));
                            }
                        }
                        section_divider(ui);
                        // The size is kept for the next start; Ctrl+＋ / − / 0 change it too (§6.2).
                        ui.label(theme::text_small("表示倍率", p.text_tertiary));
                        for zoom in theme::ZOOM_STEPS {
                            let percent = format!("{:.0}%", zoom * 100.0);
                            let active = (prefs.zoom_factor - zoom).abs() < 0.001;
                            let item_text = if active {
                                format!("{percent}（選択中）")
                            } else {
                                percent.clone()
                            };
                            let resp = menu_item_button(ui, &item_text, true);
                            ui.ctx().accesskit_node_builder(resp.id, |node| {
                                node.set_label(format!("表示倍率 {percent}"));
                            });
                            follow(&resp);
                            if resp.clicked() && !active {
                                actions.push(Action::SetZoom(zoom));
                            }
                        }
                        section_divider(ui);
                        // The app's own box: a menu strips the frame from egui's checkbox.
                        let mut reduce = prefs.reduce_motion;
                        let changed = ui
                            .horizontal(|ui| {
                                let cb = checkbox(ui, &mut reduce, None, true);
                                ui.ctx().accesskit_node_builder(cb.id, |node| {
                                    node.set_label("動きを減らす");
                                });
                                follow(&cb);
                                ui.label(theme::text_small("動きを減らす", p.text_primary));
                                cb.changed()
                            })
                            .inner;
                        if changed {
                            actions.push(Action::SetReduceMotion(reduce));
                        }
                        let keys = menu_item_button(ui, "キーボードショートカット (F1)", true);
                        follow(&keys);
                        if keys.clicked() {
                            actions.push(Action::OpenKeys);
                        }
                    });
                section_divider(ui);
                ui.label(note);
            });

            if mode == AppMode::Metadata {
                let mut chosen: Option<usize> = None;
                let mut open_modal = false;
                ui.add_enabled_ui(!preset_disabled, |ui| {
                    let resp = theme::combo_box("header-preset-select")
                        .width(136.0)
                        .height(320.0)
                        .selected_text(theme::grid_text(ui, "プリセット"))
                        .show_ui(ui, |ui| {
                            // Give names room to grow beyond the trigger. Only a name wider
                            // than the popup can show is cut with "…" and gets a full-name tip.
                            let cap = theme::popup_room(ui).min(PRESET_LIST_MAX_W);
                            let padding = 2.0 * ui.spacing().button_padding.x;
                            for (idx, preset) in presets.iter().enumerate() {
                                let kind_tag = match preset.kind {
                                    PresetKind::Convert => "[変換]",
                                    PresetKind::TagTemplate => "[タグ]",
                                    PresetKind::Artwork => "[画像]",
                                };
                                let label =
                                    egui::RichText::new(format!("{kind_tag} {}", preset.name))
                                        .text_style(egui::TextStyle::Button);
                                let cut = theme::text_width(ui, label.clone()) + padding > cap;
                                let button = egui::Button::selectable(false, label);
                                let r = if cut {
                                    ui.set_max_width(cap);
                                    ui.add(button.truncate())
                                } else {
                                    ui.add(button)
                                };
                                let tip = match (cut, &preset.description) {
                                    (true, Some(desc)) => Some(format!("{}\n{desc}", preset.name)),
                                    (true, None) => Some(preset.name.clone()),
                                    (false, desc) => desc.clone(),
                                };
                                if let Some(tip) = tip {
                                    let _ = theme::hover_text(r.clone(), tip);
                                }
                                if r.clicked() {
                                    chosen = Some(idx);
                                }
                            }
                            ui.separator();
                            let mut dummy = false;
                            if ui
                                .selectable_value(&mut dummy, true, "プリセットの登録・管理…")
                                .clicked()
                            {
                                open_modal = true;
                            }
                            theme::snap_popup_size(ui);
                        })
                        .response;
                    ui.ctx().accesskit_node_builder(resp.id, |node| {
                        node.set_label("プリセットを選択");
                    });
                });
                if let Some(idx) = chosen {
                    if let Some(preset) = presets.get(idx) {
                        actions.push(Action::ApplyPreset(Box::new(preset.clone())));
                    }
                }
                if open_modal {
                    actions.push(Action::OpenPresetModal);
                }
            }
        });
    });
    inline_status_shown
}

/// Renders the live header progress indicator with tabular numerals and a 2 px
/// brand-gradient progress line visible from both workspaces (§4.3 #1, §5.2, A7, B3).
fn header_run_status_widget(
    ui: &mut Ui,
    status: &HeaderRunStatus,
    mode: AppMode,
    max_width: f32,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ui.ctx());
    let fits_full = |full: &str| -> bool {
        let w = ui
            .painter()
            .layout_no_wrap(
                full.to_owned(),
                theme::font_num_small(),
                Color32::PLACEHOLDER,
            )
            .size()
            .x;
        theme::round_up_grid(w + theme::SPACE_4) <= max_width
    };

    let (display_text, a11y_label, progress_frac, text_color, target_mode) = match status {
        HeaderRunStatus::ConvertPlanning => (
            "確認中…".to_owned(),
            "出力先を確認中".to_owned(),
            None,
            p.text_secondary,
            (mode != AppMode::Convert).then_some(AppMode::Convert),
        ),
        HeaderRunStatus::ConvertRunning {
            done,
            total,
            stopping,
        } => {
            let prefix = if *stopping { "停止中" } else { "変換中" };
            let full = format!("{prefix} {done} / {total}");
            let shown = if fits_full(&full) {
                full.clone()
            } else {
                format!("{done} / {total}")
            };
            let frac = if *total > 0 {
                (*done as f32 / *total as f32).clamp(0.04, 1.0)
            } else {
                0.04
            };
            (
                shown,
                full,
                Some(frac),
                if *stopping {
                    p.warning_text
                } else {
                    p.text_primary
                },
                (mode != AppMode::Convert).then_some(AppMode::Convert),
            )
        }
        HeaderRunStatus::ConvertFinished { succeeded, failed } => {
            let text = if *failed == 0 {
                format!("変換完了 {succeeded} 件")
            } else {
                format!("変換完了 成功 {succeeded}、失敗 {failed}")
            };
            let shown = if fits_full(&text) {
                text.clone()
            } else {
                format!("完了 {succeeded}")
            };
            (
                shown,
                text,
                None,
                if *failed > 0 {
                    p.warning_text
                } else {
                    p.success
                },
                Some(AppMode::Convert),
            )
        }
        HeaderRunStatus::MetadataSaving {
            done,
            total,
            stopping,
        } => {
            let prefix = if *stopping {
                "停止中"
            } else {
                "上書き保存中"
            };
            let full = format!("{prefix} {done} / {total}");
            let shown = if fits_full(&full) {
                full.clone()
            } else {
                format!("{done} / {total}")
            };
            let frac = if *total > 0 {
                (*done as f32 / *total as f32).clamp(0.04, 1.0)
            } else {
                0.04
            };
            (
                shown,
                full,
                Some(frac),
                p.text_primary,
                Some(AppMode::Metadata),
            )
        }
    };

    let galley =
        ui.painter()
            .layout_no_wrap(display_text, theme::font_num_small(), Color32::PLACEHOLDER);
    let width = theme::round_up_grid(galley.size().x + theme::SPACE_4)
        .clamp(theme::CONTROL_HEIGHT, max_width.max(theme::CONTROL_HEIGHT));
    let size = vec2(width, theme::CONTROL_HEIGHT);

    let status_container = UiBuilder::new().accessibility_role(Role::Status);
    ui.scope_builder(status_container, |ui| {
        let sense = if target_mode.is_some() {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(size, sense);
        if target_mode.is_some() {
            let btn_label = format!("{a11y_label}（クリックして表示）");
            response.widget_info(|| WidgetInfo::labeled(Role::Button, true, btn_label.clone()));
        } else {
            response.widget_info(|| WidgetInfo::labeled(Role::Label, true, a11y_label.clone()));
        }

        let hovered = target_mode.is_some() && response.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, theme::RADIUS_CONTROL, p.bg_raised);
        }
        if response.has_focus() {
            theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
        }

        let text_y = if progress_frac.is_some() {
            rect.center().y - 3.0 - galley.size().y / 2.0
        } else {
            rect.center().y - galley.size().y / 2.0
        };
        let clipped = ui.painter().with_clip_rect(rect.shrink2(vec2(2.0, 0.0)));
        clipped.galley(
            pos2(rect.center().x - galley.size().x / 2.0, text_y),
            galley,
            text_color,
        );

        if let Some(frac) = progress_frac {
            let track = Rect::from_min_max(
                pos2(rect.left() + theme::SPACE_2, rect.bottom() - 5.0),
                pos2(rect.right() - theme::SPACE_2, rect.bottom() - 3.0),
            );
            ui.painter()
                .rect_filled(track, theme::RADIUS_NONE, p.line_hair);
            paint_brand_progress_line(ui, track, frac);
        }

        if let Some(dest) = target_mode {
            if response.clicked() {
                actions.push(Action::SwitchMode(dest));
            }
        }
    });
}

/// Paints a thin horizontal brand-gradient progress bar inside `track` (§5.2).
/// The progress line. When a track finishes, the line closes in on the new length
/// over 280 ms instead of jumping (§5.5 遅い); both places it is drawn share it.
fn paint_brand_progress_line(ui: &Ui, track: Rect, frac: f32) {
    let p = theme::palette(ui.ctx());
    let frac = theme::eased_value(
        ui.ctx(),
        Id::unique("run-progress-line"),
        frac.clamp(0.0, 1.0),
        theme::MOTION_SLOW,
    );
    let filled_w = (track.width() * frac).max(2.0);
    let segments = 12;
    let seg_w = filled_w / segments as f32;
    for i in 0..segments {
        let t = i as f32 / (segments - 1) as f32;
        let color = theme::lerp_color(p.brand_from, p.brand_to, t);
        let x0 = track.left() + i as f32 * seg_w;
        let r = Rect::from_min_max(
            pos2(x0, track.top()),
            pos2(x0 + seg_w + 0.5, track.bottom()),
        );
        ui.painter().rect_filled(r, theme::RADIUS_NONE, color);
    }
}

/// Permanent 32 pt "Direct Edit Mode" band rendered immediately beneath the header in Tag Edit
/// across every state (empty, loaded, editing, save confirm, busy; v2 §2.6 #3, AC8).
fn show_direct_edit_mode_band(ui: &mut Ui) {
    let p = theme::palette(ui.ctx());
    let full_text = "直接編集モード：上書き保存すると、選んだファイル自体を書き換えます（上書き保存の前に差分を確認・履歴から元に戻せます）";
    let compact_text = "直接編集モード：上書き保存で元ファイルを書き換えます";
    let avail_w = ui.available_width();
    let body_text = if avail_w >= 860.0 {
        "：上書き保存すると、選んだファイル自体を書き換えます（上書き保存の前に差分を確認・履歴から元に戻せます）"
    } else {
        "：上書き保存で元ファイルを書き換えます"
    };

    let status_builder = UiBuilder::new()
        .accessibility_role(Role::Status)
        .accessibility_label(full_text);
    ui.scope_builder(status_builder, |ui| {
        ui.allocate_ui_with_layout(
            vec2(avail_w, theme::CONTROL_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = theme::SPACE_1;
                let (icon_r, icon_resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                queue::paint_warning(ui, icon_r.center(), 6.0, p.warning);
                icon_resp.widget_info(|| WidgetInfo::labeled(Role::Image, true, "直接編集の注意"));

                let heading_galley = ui.painter().layout_no_wrap(
                    "直接編集モード".to_owned(),
                    theme::font_emphasis(),
                    p.warning_text,
                );
                let heading_w = heading_galley.size().x;
                let (h_rect, h_resp) =
                    ui.allocate_exact_size(vec2(heading_w, theme::CONTROL_HEIGHT), Sense::hover());
                h_resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, "直接編集モード"));
                ui.painter().galley(
                    pos2(
                        h_rect.left(),
                        h_rect.center().y - heading_galley.size().y * 0.5,
                    ),
                    heading_galley,
                    p.warning_text,
                );

                let text_w = (ui.available_width()).max(32.0);
                let mut job = egui::text::LayoutJob::single_section(
                    body_text.to_owned(),
                    egui::TextFormat {
                        font_id: theme::font_body(),
                        color: p.text_primary,
                        line_height: Some(theme::LINE_HEIGHT_BODY),
                        ..Default::default()
                    },
                );
                job.wrap.max_width = text_w;
                job.wrap.max_rows = 1;
                job.wrap.break_anywhere = true;
                job.wrap.overflow_character = Some('…');
                let galley = ui.painter().layout_job(job);
                let (t_rect, t_resp) =
                    ui.allocate_exact_size(vec2(text_w, theme::CONTROL_HEIGHT), Sense::hover());
                let spoken = if avail_w >= 860.0 {
                    full_text
                } else {
                    compact_text
                };
                t_resp.widget_info(|| WidgetInfo::labeled(Role::Label, true, spoken));
                ui.ctx().accesskit_node_builder(t_resp.id, |node| {
                    node.set_description(full_text);
                });
                let clipped = ui.painter().with_clip_rect(t_rect);
                clipped.galley(
                    pos2(t_rect.left(), t_rect.center().y - galley.size().y * 0.5),
                    galley,
                    p.text_primary,
                );
                theme::hover_text(t_resp, full_text);
            },
        );
    });
}

fn mode_tab_list(
    ui: &mut Ui,
    current: AppMode,
    dirty_metadata_files: usize,
    show_sublabel: bool,
    actions: &mut Vec<Action>,
) {
    let tablist = UiBuilder::new()
        .accessibility_role(Role::TabList)
        .accessibility_label("ワークスペース切替");
    ui.scope_builder(tablist, |ui| {
        ui.horizontal(|ui| {
            // v3 §3.2: 8 pt (`GAP_RELATED`) between workspace tabs.
            ui.spacing_mut().item_spacing.x = theme::GAP_RELATED;
            let responses: Vec<Response> = AppMode::ALL
                .iter()
                .map(|(tab_mode, label)| {
                    let show_dot = *tab_mode == AppMode::Metadata && dirty_metadata_files > 0;
                    let sublabel =
                        (*tab_mode == AppMode::Metadata && show_sublabel).then_some("直接編集");
                    mode_tab(
                        ui,
                        *tab_mode,
                        label,
                        sublabel,
                        *tab_mode == current,
                        show_dot,
                    )
                })
                .collect();

            for (resp, (tab_mode, _)) in responses.iter().zip(AppMode::ALL) {
                if resp.clicked() && tab_mode != current {
                    actions.push(Action::SwitchMode(tab_mode));
                }
            }

            let Some(focused) = responses.iter().position(Response::has_focus) else {
                return;
            };
            let arrows = EventFilter {
                horizontal_arrows: true,
                ..Default::default()
            };
            ui.memory_mut(|mem| mem.set_focus_lock_filter(responses[focused].id, arrows));
            let step = ui.input_mut(|input| {
                let forward = input.consume_key(Modifiers::NONE, Key::ArrowRight);
                let back = input.consume_key(Modifiers::NONE, Key::ArrowLeft);
                isize::from(forward) - isize::from(back)
            });
            if step != 0 {
                let next =
                    (focused as isize + step).rem_euclid(AppMode::ALL.len() as isize) as usize;
                let next_mode = AppMode::ALL[next].0;
                actions.push(Action::SwitchMode(next_mode));
                responses[next].request_focus();
            }
        });
    });
}

fn mode_tab(
    ui: &mut Ui,
    tab_mode: AppMode,
    label: &str,
    sublabel: Option<&str>,
    selected: bool,
    dirty_dot: bool,
) -> Response {
    let p = theme::palette(ui.ctx());
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        theme::font_emphasis(),
        Color32::PLACEHOLDER,
    );
    let sub_galley = sublabel.map(|sub| {
        ui.painter()
            .layout_no_wrap(sub.to_owned(), theme::font_small(), Color32::PLACEHOLDER)
    });
    let dot_extra = if dirty_dot { theme::SPACE_3 } else { 0.0 };
    let sub_extra = sub_galley
        .as_ref()
        .map_or(0.0, |g| theme::SPACE_1 + g.size().x);
    let width = theme::round_up_grid(galley.size().x + theme::SPACE_6 + dot_extra + sub_extra)
        .max(theme::CONTROL_HEIGHT);
    let size = vec2(width, theme::CONTROL_HEIGHT);
    // Roving tabindex: only the selected tab is a Tab stop; arrows switch tabs.
    let sense = if selected {
        Sense::click()
    } else {
        Sense::CLICK
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, label));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_selected(selected);
        if tab_mode == AppMode::Metadata {
            node.set_description("直接編集：選んだファイル自体を書き換えます");
        }
    });

    let active_accent = match tab_mode {
        AppMode::Convert => p.signal,
        AppMode::Metadata => p.warning,
    };
    let (border, fill, text_color) = if selected || response.hovered() {
        (p.line_control, p.bg_raised, p.text_primary)
    } else {
        (p.line_hair, Color32::TRANSPARENT, p.text_secondary)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        theme::RADIUS_CONTROL,
        fill,
        Stroke::new(theme::hair(ui.ctx()), border),
        egui::StrokeKind::Inside,
    );
    if selected {
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 1.0, rect.bottom() - 2.0),
            egui::pos2(rect.right() - 1.0, rect.bottom()),
        );
        painter.rect_filled(bar, theme::RADIUS_NONE, active_accent);
    }
    let content_w = dot_extra + galley.size().x + sub_extra;
    let start_x = rect.center().x - content_w * 0.5;
    let text_x = if dirty_dot {
        painter.circle_filled(
            egui::pos2(start_x + 4.0, rect.center().y),
            theme::CHANGE_DOT_RADIUS,
            p.edited,
        );
        start_x + dot_extra
    } else {
        start_x
    };
    let main_w = galley.size().x;
    painter.galley(
        egui::pos2(text_x, rect.center().y - galley.size().y / 2.0),
        galley,
        text_color,
    );
    if let Some(sub) = sub_galley {
        let sub_color = if selected {
            p.warning_text
        } else {
            p.text_tertiary
        };
        painter.galley(
            egui::pos2(
                text_x + main_w + theme::SPACE_1,
                rect.center().y - sub.size().y / 2.0,
            ),
            sub,
            sub_color,
        );
    }
    if response.has_focus() {
        theme::focus_ring(ui, rect, theme::RADIUS_CONTROL);
    }
    response
}

fn show_preset_modal(
    ctx: &Context,
    presets: &[Preset],
    save_name: &mut String,
    save_desc: &mut String,
    notice: &Option<String>,
    open: &mut bool,
    actions: &mut Vec<Action>,
) {
    let p = theme::palette(ctx);
    let screen = ctx.content_rect();
    // A modal layer: while it is open, Tab stays in the dialog and the window below
    // takes no input (§6.4).
    ctx.memory_mut(|memory| {
        memory.set_modal_layer(egui::LayerId::new(
            Order::Foreground,
            Id::unique("preset-modal"),
        ));
    });
    egui::Area::new(Id::unique("preset-modal-backdrop"))
        .fixed_pos(screen.min)
        .order(Order::Middle)
        .interactable(true)
        .show(ctx, |ui| {
            let (_, resp) = ui.allocate_exact_size(screen.size(), Sense::CLICK);
            resp.widget_info(|| {
                WidgetInfo::labeled(Role::GenericContainer, true, "プリセット画面背景")
            });
            ui.painter()
                .rect_filled(screen, theme::RADIUS_NONE, p.scrim);
        });

    egui::Area::new(Id::unique("preset-modal"))
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .order(Order::Foreground)
        .show(ctx, |ui| {
            let dialog = UiBuilder::new()
                .accessibility_role(Role::Dialog)
                .accessibility_label("プリセットの登録・管理");
            ui.scope_builder(dialog, |ui| {
                theme::panel_surface(ui.ctx(), p).show(ui, |ui| {
                    ui.set_width(theme::round_down_grid(screen.width() - 48.0).clamp(380.0, 520.0));
                    ui.horizontal(|ui| {
                        ui.label(theme::text_heading(
                            "プリセットの登録・管理",
                            p.text_primary,
                        ));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_button(ui, "プリセット管理を閉じる", true, paint_close)
                                .clicked()
                            {
                                *open = false;
                            }
                        });
                    });
                    // A short window (720 × 560 at 150%) is lower than the dialog: all under
                    // the title scrolls under a visible bar, so the title, its close button
                    // and the last 適用 stay within reach (B1).
                    let body_h = theme::round_down_grid(
                        screen.height()
                            - 2.0 * theme::SPACE_6
                            - 2.0 * theme::SPACE_4
                            - theme::CONTROL_HEIGHT
                            - theme::SPACE_2,
                    );
                    ui.spacing_mut().scroll = theme::scroll_style();
                    // Not bound by what the dialog took last frame (egui sizes an area by it).
                    let area = egui::ScrollArea::vertical()
                        .id_salt("preset-modal-body")
                        .max_height(body_h)
                        .min_scrolled_height(body_h)
                        .auto_shrink([false, true]);
                    // Tab moves through the body; the newly focused control scrolls into view.
                    theme::show_following_focus(area, ui, |ui| {
                        let compact_divider = |ui: &mut Ui| {
                            ui.add_space(theme::SPACE_1);
                            let y = ui.cursor().top();
                            theme::hline_hair(ui, ui.max_rect().x_range(), y, p.line_hair);
                            ui.add_space(theme::SPACE_2);
                        };
                        small(
                            ui,
                            "よく使う変換設定に名前を付けて登録できます。登録した設定は外部ツール連携（MCP）からも同じ名前で使えます。",
                            p.text_secondary,
                        );
                        if let Some(msg) = notice {
                            ui.add_space(theme::SPACE_1);
                            small(ui, msg, p.signal);
                        }

                        compact_divider(ui);
                        heading(ui, "現在の変換設定を新規登録");
                        let name_lbl = ui
                            .label(theme::text_small("プリセット名", p.text_secondary))
                            .id;
                        ui.add(
                            egui::TextEdit::singleline(save_name)
                                .desired_width(ui.available_width())
                                .min_size(vec2(ui.available_width(), theme::CONTROL_HEIGHT))
                                .align(Align2::LEFT_CENTER)
                                .hint_text("例: 同人アルバム配布用"),
                        )
                        .labelled_by(name_lbl);
                        let desc_lbl = ui
                            .label(theme::text_small("説明 (任意)", p.text_secondary))
                            .id;
                        ui.add(
                            egui::TextEdit::singleline(save_desc)
                                .desired_width(ui.available_width())
                                .min_size(vec2(ui.available_width(), theme::CONTROL_HEIGHT))
                                .align(Align2::LEFT_CENTER)
                                .hint_text("例: MP3 320 kbps + C2PA 除去"),
                        )
                        .labelled_by(desc_lbl);

                        let can_save = !save_name.trim().is_empty();
                        let save_btn = button(ui, "現在の設定を登録", Tone::Primary, can_save);
                        if !can_save {
                            let reason = "プリセット名を入力すると登録できます";
                            queue::describe(&save_btn, reason);
                            theme::hover_text(save_btn, reason);
                        } else if save_btn.clicked() {
                            actions.push(Action::SaveCurrentConvertPreset {
                                name: save_name.trim().to_owned(),
                                description: save_desc.trim().to_owned(),
                            });
                        }

                        compact_divider(ui);
                        heading(ui, "登録済みプリセット");
                        ui.scope(|ui| {
                            ui.spacing_mut().item_spacing.y = theme::SPACE_1;
                            for preset in presets {
                                ui.horizontal(|ui| {
                                    // A long name is cut with "…" before 適用 and 削除 (B1, B8).
                                    let gap = ui.spacing().item_spacing.x;
                                    let mut buttons_w =
                                        queue::button_width(ui, "適用", Tone::Neutral) + gap;
                                    if !preset.builtin {
                                        buttons_w +=
                                            queue::button_width(ui, "削除", Tone::Neutral) + gap;
                                    }
                                    ui.scope(|ui| {
                                        ui.set_max_width(ui.available_width() - buttons_w);
                                        theme::truncated_label(
                                            ui,
                                            theme::text_small(&preset.name, p.text_primary),
                                        );
                                        if preset.builtin {
                                            ui.label(theme::text_small(
                                                "(組み込み)",
                                                p.text_tertiary,
                                            ));
                                        }
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if !preset.builtin
                                            && button(ui, "削除", Tone::Neutral, true).clicked()
                                        {
                                            actions.push(Action::DeleteUserPreset(
                                                preset.name.clone(),
                                            ));
                                        }
                                        if button(ui, "適用", Tone::Neutral, true).clicked() {
                                            actions.push(Action::ApplyPreset(Box::new(
                                                preset.clone(),
                                            )));
                                            *open = false;
                                        }
                                    });
                                });
                            }
                        });
                        ui.add_space(theme::GAP_INLINE);
                        ui.label(theme::text_small(
                            "設定ファイル: presets.json",
                            p.text_tertiary,
                        ));
                    });
                    theme::snap_popup_size(ui);
                });
            });
        });
}

/// The Convert workspace's right-hand slot: the open tool's panel, else the
/// detail settings or the inspector (§4.2, §4.6).
#[allow(clippy::too_many_arguments)]
/// Lays `add` out in exactly `size` at the cursor and clips it there, so content
/// that does not fit a short window never pushes the execution bar out of it (B1).
fn fixed_body(ui: &mut Ui, size: egui::Vec2, add: impl FnOnce(&mut Ui)) {
    let (_, rect) = ui.allocate_space(size);
    let mut body = ui.new_child(
        UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min)),
    );
    body.set_clip_rect(rect.intersect(ui.clip_rect()));
    body.set_width(size.x);
    body.set_min_height(size.y);
    body.set_max_height(size.y);
    add(&mut body);
}

fn narrow_inspector_width(window_width: f32) -> f32 {
    theme::round_down_grid(INSPECTOR_WIDTH.min(window_width - theme::SPACE_6))
}

/// The panel swapped into the inspector slot fades in over 160 ms (§5.5 標準). Only
/// paint follows the fade, so the controls are where they will be from the first frame.
fn fade_in_panel(ui: &mut Ui, slot: &str, panel: impl std::hash::Hash + std::fmt::Debug) {
    let key = egui::Id::unique(&panel).value();
    let t = theme::transition(
        ui.ctx(),
        egui::Id::unique(("panel-fade", slot)),
        key,
        theme::MOTION_STANDARD,
    );
    ui.multiply_opacity(t);
}

#[allow(clippy::too_many_arguments)]
fn convert_side_panel(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &mut Settings,
    playback: &PlaybackSession,
    view: &mut ViewState,
    run: Run,
    wide: bool,
    tool: Option<(ToolKind, &ToolPreview<EntryId>)>,
    actions: &mut Vec<Action>,
) {
    keyboard::region(ui, Region::Inspector, |ui| {
        fade_in_panel(
            ui,
            "convert-inspector",
            (tool.map(|(kind, _)| kind), view.advanced_open),
        );
        convert_side_panel_content(
            ui, session, rows, settings, playback, view, run, wide, tool, actions,
        );
    });
}

#[allow(clippy::too_many_arguments)]
fn convert_side_panel_content(
    ui: &mut Ui,
    session: &Session,
    rows: &[TrackRow<'_>],
    settings: &mut Settings,
    playback: &PlaybackSession,
    view: &mut ViewState,
    run: Run,
    wide: bool,
    tool: Option<(ToolKind, &ToolPreview<EntryId>)>,
    actions: &mut Vec<Action>,
) {
    let Some((kind, preview)) = tool else {
        convert_inspector::show_convert_inspector(
            ui,
            session,
            rows,
            settings,
            playback,
            run,
            wide,
            &mut view.advanced_open,
            &mut view.convert_narrow_inspector_open,
            &mut view.inspector,
            &view.artwork_previews,
            actions,
        );
        return;
    };
    let acts_on_all = tools::convert_acts_on_all(kind, &view.convert_tools);
    let targets = tools::convert_targets(session, rows, acts_on_all);
    let scope_label = if acts_on_all {
        "すべての曲（あとから追加した曲にも）".to_owned()
    } else if rows
        .iter()
        .any(|row| row.editable && session.selection.contains(row.id))
    {
        format!("選択した {} 曲", targets.len())
    } else {
        format!("すべての曲（{} 曲）", targets.len())
    };
    let context = tools::PanelContext {
        workspace: Workspace::Convert,
        scope_label,
        paths: targets
            .iter()
            .filter_map(|row| row.primary.source.path.as_deref())
            .collect(),
        enabled: !run.locked(),
        destination: Some(tools::DestinationContext {
            output_dir: settings.output_dir.as_deref(),
            default_tooltip: queue::default_destination_tooltip(session),
        }),
    };
    let outcome = tools::show_tool_panel(ui, kind, &mut view.convert_tools, preview, &context);
    if outcome.pick_output_dir {
        actions.push(Action::PickOutputDir);
    }
    if outcome.apply {
        if let Some(command) = tools::convert_apply_command(preview) {
            actions.push(Action::Session(command));
        }
        view.convert_tools.active_tool = None;
    }
    if let Some((_, action)) = outcome.quick {
        let as_rule = view.convert_tools.as_rule;
        if let Some(command) =
            tools::convert_quick_command(session, rows, settings, as_rule, action)
        {
            actions.push(Action::Session(command));
        }
    }
    if outcome.close {
        view.convert_tools.active_tool = None;
    }
}

fn apply_convert_preset_to_settings(payload: &ConvertPresetPayload, settings: &mut Settings) {
    if let Some((first, rest)) = payload.formats.split_first() {
        let mut formats = FormatSet::only(first.to_output_format_kind());
        for kind in rest {
            formats = formats.with(kind.to_output_format_kind());
        }
        settings.formats = formats;
    }
    settings.append_suffix = payload.append_suffix;
    settings.normalize_enabled = payload.normalize.enabled;
    settings.head_ms = SilenceMs::new(payload.normalize.head_ms);
    settings.tail_ms = SilenceMs::new(payload.normalize.tail_ms);
    settings.fade_out = payload
        .normalize
        .fade_out
        .map(|f| FadeOut::new(f.len_ms, f.threshold_dbfs, f.detect_window_ms));
    match payload.mp3.mode {
        Mp3ModeSpec::Cbr => {
            settings.mp3_mode = Mp3Mode::Cbr;
            if let Some(kbps) = payload.mp3.kbps.and_then(|k| Mp3CbrKbps::from_kbps(k).ok()) {
                settings.mp3_kbps = kbps;
            }
        }
        Mp3ModeSpec::Vbr => {
            settings.mp3_mode = Mp3Mode::Vbr;
            if let Some(q) = payload.mp3.quality.and_then(|q| Mp3VbrQuality::new(q).ok()) {
                settings.mp3_vbr_quality = q;
            }
        }
    }
    if let Ok(q) = OggQuality::new(payload.ogg.quality) {
        settings.ogg_quality = q;
    }
    settings.ogg_mono = payload.ogg.mono;
    settings.copy_metadata = payload.copy_metadata;
    settings.keep_c2pa = payload.keep_c2pa;
    settings.metadata_options = OutputMetadataOptions {
        wav_tag_policy: payload.wav_tag_policy,
        id3v2_version: payload.id3v2_version,
        ogg_metadata_mode: payload.ogg.metadata_mode,
    };
}

fn settings_to_convert_preset(
    settings: &Settings,
    metadata_patch: Option<TagPatch>,
) -> ConvertPresetPayload {
    let formats: Vec<ConvertFormatName> = settings
        .formats
        .iter()
        .map(|k| match k {
            OutputFormatKind::Wav => ConvertFormatName::Wav,
            OutputFormatKind::Mp3 => ConvertFormatName::Mp3,
            OutputFormatKind::Ogg => ConvertFormatName::Ogg,
            OutputFormatKind::Flac => ConvertFormatName::Flac,
        })
        .collect();
    let mp3 = match settings.mp3_bitrate_mode() {
        Mp3BitrateMode::Cbr(kbps) => Mp3OptionsSpec {
            mode: Mp3ModeSpec::Cbr,
            kbps: Some(kbps.as_kbps()),
            quality: None,
        },
        Mp3BitrateMode::Vbr(q) => Mp3OptionsSpec {
            mode: Mp3ModeSpec::Vbr,
            kbps: None,
            quality: Some(q.value()),
        },
    };
    ConvertPresetPayload {
        formats,
        append_suffix: settings.append_suffix,
        filename_template: None,
        normalize: NormalizeSpec {
            enabled: settings.normalize_enabled,
            head_ms: settings.head_ms.get(),
            tail_ms: settings.tail_ms.get(),
            threshold_dbfs: -60.0,
            fade_out: settings.fade_out.map(|f| {
                let c = f.config();
                FadeOutSpec {
                    len_ms: c.fade_len_ms,
                    threshold_dbfs: c.threshold_dbfs,
                    detect_window_ms: c.detect_window_ms,
                }
            }),
        },
        mp3,
        ogg: OggOptionsSpec {
            quality: settings.ogg_quality.value(),
            mono: settings.ogg_mono,
            metadata_mode: settings.metadata_options.ogg_metadata_mode,
        },
        copy_metadata: settings.copy_metadata,
        keep_c2pa: settings.keep_c2pa,
        wav_tag_policy: settings.metadata_options.wav_tag_policy,
        id3v2_version: settings.metadata_options.id3v2_version,
        metadata_patch,
        transform_actions: Vec::new(),
    }
}

pub fn native_options() -> eframe::NativeOptions {
    let icon = eframe::icon_data::from_png_bytes(ICON_PNG).expect("the bundled icon is a PNG");
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_inner_size([1120.0, 760.0])
            .with_min_inner_size([720.0, 560.0])
            .with_icon(icon),
        centered: true,
        // `theme::install` loads the fonts; the system font fallback is not compiled in.
        system_font_fallback: false,
        ..Default::default()
    }
}

/// Runs the window. When OpenGL 2 is missing (some VMs and remote desktops),
/// a native dialog says so instead of the process vanishing.
pub fn run() -> ExitCode {
    let result = eframe::run_native(
        TITLE,
        native_options(),
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    );
    let Err(error) = result else {
        return ExitCode::SUCCESS;
    };
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(TITLE)
        .set_description(format!(
            "画面を表示できませんでした。このアプリには OpenGL 2.0 以上に対応したグラフィックスドライバーが必要です。\
             リモートデスクトップや GPU のない仮想マシンでは起動できないことがあります。\n\n詳細: {error}"
        ))
        .show();
    ExitCode::FAILURE
}

impl App {
    /// Test-only constructor injecting a deterministic [`AudioOutput`] (e.g. `FakeAudioOutput`)
    /// and isolated `ui_prefs.json` path without touching OS WASAPI hardware.
    #[doc(hidden)]
    pub fn new_with_playback_output(
        cc: &eframe::CreationContext<'_>,
        prefs_path: PathBuf,
        output: Box<dyn crate::playback::wasapi::AudioOutput>,
    ) -> Self {
        let repaint_playback = cc.egui_ctx.clone();
        let playback_worker =
            PlaybackWorker::spawn_with_output(output, move || repaint_playback.request_repaint());
        Self::new_with_prefs_and_playback(cc, prefs_path, playback_worker)
    }
}
