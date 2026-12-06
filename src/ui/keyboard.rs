//! Moving between the window's regions with F6 / Shift+F6, and the key list on
//! F1 (`docs/ARCHITECTURE.md` §13).

use egui::accesskit::Role;
use egui::{
    vec2, Align, Align2, Context, FocusDirection, Id, LayerId, Layout, Order, Rect, Sense, Ui,
    UiBuilder, WidgetInfo,
};

use super::queue::{icon_button, paint_close};
use super::theme;

/// The regions F6 moves through, in order (§6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Region {
    Header,
    Settings,
    Tools,
    Table,
    Inspector,
    Playback,
    ExecBar,
}

impl Region {
    pub(super) const ORDER: [Self; 7] = [
        Self::Header,
        Self::Settings,
        Self::Tools,
        Self::Table,
        Self::Inspector,
        Self::Playback,
        Self::ExecBar,
    ];

    /// Read when F6 brings the focus here.
    const fn name(self) -> &'static str {
        match self {
            Self::Header => "ヘッダー",
            Self::Settings => "変換設定",
            Self::Tools => "ツール",
            Self::Table => "表",
            Self::Inspector => "詳細・編集パネル",
            Self::Playback => "試聴バー",
            Self::ExecBar => "実行バー",
        }
    }
}

/// Where each region was drawn, and a region F6 is handing the focus to.
#[derive(Debug, Clone, Default)]
struct Regions {
    last: Vec<(Region, Rect)>,
    this: Vec<(Region, Rect)>,
    /// The region, and whether its anchor already holds the focus.
    request: Option<(Region, bool)>,
}

fn regions_id() -> Id {
    Id::unique("f6-regions")
}

/// Starts a frame: the regions drawn last frame are the ones F6 can go to.
pub(super) fn begin_frame(ctx: &Context) {
    ctx.data_mut(|data| {
        let regions = data.get_temp_mut_or_default::<Regions>(regions_id());
        regions.last = std::mem::take(&mut regions.this);
    });
}

/// F6 (or Shift+F6 with `backwards`): the next region drawn after the one with the
/// focus, wrapping around; the first one when nothing has the focus.
pub(super) fn cycle(ctx: &Context, backwards: bool) {
    let focused = ctx
        .memory(|memory| memory.focused())
        .and_then(|id| ctx.read_response(id))
        .map(|response| response.rect.center());
    ctx.data_mut(|data| {
        let regions = data.get_temp_mut_or_default::<Regions>(regions_id());
        let present: Vec<Region> = Region::ORDER
            .into_iter()
            .filter(|region| regions.last.iter().any(|(drawn, _)| drawn == region))
            .collect();
        if present.is_empty() {
            return;
        }
        let current = focused.and_then(|center| {
            regions
                .last
                .iter()
                .find(|(_, rect)| rect.contains(center))
                .and_then(|(region, _)| present.iter().position(|r| r == region))
        });
        let count = present.len();
        let next = match (current, backwards) {
            (None, false) => 0,
            (None, true) => count - 1,
            (Some(at), false) => (at + 1) % count,
            (Some(at), true) => (at + count - 1) % count,
        };
        regions.request = Some((present[next], false));
    });
}

/// Draws one region's widgets. It records where the region is, and when F6 sent
/// the focus here, gives it to the region's first widget: an anchor before the
/// widgets takes the focus for a frame, then passes it on like Tab does.
pub(super) fn region<R>(ui: &mut Ui, region: Region, add: impl FnOnce(&mut Ui) -> R) -> R {
    let id = Id::unique(("f6-anchor", region));
    let request = ui.data(|data| {
        data.get_temp::<Regions>(regions_id())
            .and_then(|regions| regions.request)
            .filter(|(target, _)| *target == region)
    });
    if let Some((_, holds_focus)) = request {
        if holds_focus {
            ui.memory_mut(|memory| memory.move_focus(FocusDirection::Next));
        }
        let anchor = ui.interact(
            Rect::from_min_size(ui.cursor().min, vec2(1.0, 1.0)),
            id,
            Sense::focusable_noninteractive(),
        );
        anchor.widget_info(|| WidgetInfo::labeled(Role::Group, true, region.name()));
        if holds_focus {
            set_request(ui.ctx(), None);
        } else {
            anchor.request_focus();
            set_request(ui.ctx(), Some((region, true)));
        }
    }
    let inner = ui.scope(add);
    let rect = inner.response.rect;
    ui.data_mut(|data| {
        data.get_temp_mut_or_default::<Regions>(regions_id())
            .this
            .push((region, rect));
    });
    inner.inner
}

fn set_request(ctx: &Context, request: Option<(Region, bool)>) {
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<Regions>(regions_id())
            .request = request
    });
}

/// The keys the window answers to (§6.3, playback preview design §4.1), in the order the F1 list shows them.
pub(super) const KEYS: [(&str, &str); 25] = [
    (
        "F6、Shift+F6",
        "各エリアを順に移動（ヘッダー、変換設定、ツール、表、詳細・編集パネル、試聴バー、実行バー）",
    ),
    ("Tab、Shift+Tab", "エリア内の項目を順に移動"),
    ("上下左右の矢印（表の中）", "セルを移動"),
    ("Space（表の中）", "行の選択を切り替える"),
    ("Shift+上下の矢印、Ctrl+A", "範囲選択、全選択"),
    ("Enter、F2", "セルを編集する。Enter で確定、Esc で取り消す"),
    (
        "左右の矢印（無音定規のつまみ）",
        "50 ms ずつ移動（Shift を押しながらで 250 ms ずつ）",
    ),
    (
        "Ctrl+Space、P",
        "選択中の曲を試聴 / 一時停止（未選択時は先頭行）",
    ),
    ("B", "変換前と変換後を切り替える（試聴バー表示中）"),
    ("[、]", "冒頭から試聴、末尾付近から試聴（試聴バー表示中）"),
    ("J、L", "2 秒戻る、2 秒進む（Shift を押しながらで 10 秒）"),
    (
        "左右の矢印（再生位置）",
        "2 秒移動（Shift で 10 秒、Home / End で先頭や末尾）",
    ),
    (
        "M、上下の矢印（音量）",
        "ミュート切替、音量を 5% ずつ調整（Shift で 10%）",
    ),
    (
        "Alt+Enter",
        "折りたたまれた変換設定・編集パネルを開く / 閉じる（幅が狭いとき）",
    ),
    ("Delete", "選択した行を一覧から外す（ファイルは消さない）"),
    ("Ctrl+O、Ctrl+Shift+O", "ファイルを追加、フォルダーを追加"),
    ("Ctrl+Enter", "メインの操作を実行（確認、変換、上書き保存）"),
    ("Ctrl+S", "タグ編集で、変更を確認して上書き保存"),
    ("Ctrl+Z、Ctrl+Y", "元に戻す、やり直す"),
    ("Ctrl+F", "検索欄へ移動"),
    ("Ctrl+K", "連番"),
    ("Ctrl+V", "ジャケットを貼り付け（文字入力中を除く）"),
    ("Ctrl+＋、Ctrl+－、Ctrl+0", "表示を拡大、縮小、100% に戻す"),
    (
        "Esc",
        "編集の取り消し、パネルを閉じる、確認から戻る、選択を解く、試聴を停止の順に効く",
    ),
    ("F1", "この一覧を開く / 閉じる"),
];

/// The key list (F1): a dialog over the window. While it is open the rest of the
/// window takes no input and Tab stays inside it (§6.4).
pub(super) fn show_keys_dialog(ctx: &Context, open: &mut bool) {
    let p = theme::palette(ctx);
    let screen = ctx.content_rect();
    let layer = LayerId::new(Order::Foreground, Id::unique("keys-dialog"));
    ctx.memory_mut(|memory| memory.set_modal_layer(layer));
    egui::Area::new(Id::unique("keys-dialog-backdrop"))
        .fixed_pos(screen.min)
        .order(Order::Middle)
        .show(ctx, |ui| {
            ui.painter()
                .rect_filled(screen, theme::RADIUS_NONE, p.scrim);
        });
    egui::Area::new(layer.id)
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .show(ctx, |ui| {
            let dialog = UiBuilder::new()
                .accessibility_role(Role::Dialog)
                .accessibility_label("キーボードショートカット");
            ui.scope_builder(dialog, |ui| {
                theme::panel_surface(ui.ctx(), p).show(ui, |ui| {
                    let width = theme::round_down_grid(screen.width() - 48.0).clamp(320.0, 640.0);
                    ui.set_width(width);
                    ui.horizontal(|ui| {
                        ui.label(theme::text_heading(
                            "キーボードショートカット",
                            p.text_primary,
                        ));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_button(
                                ui,
                                "キーボードショートカットを閉じる",
                                true,
                                paint_close,
                            )
                            .clicked()
                            {
                                *open = false;
                            }
                        });
                    });
                    ui.add_space(theme::SPACE_2);
                    let max_h = (screen.height() - 160.0).max(120.0);
                    // The list is longer than the dialog; the bar says so before any hover.
                    ui.spacing_mut().scroll = theme::scroll_style();
                    egui::ScrollArea::vertical()
                        .max_height(max_h)
                        .min_scrolled_height(max_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            let key_w = (width * 0.38).min(232.0);
                            for (index, (keys, action)) in KEYS.iter().enumerate() {
                                if index > 0 {
                                    theme::hline_hair(
                                        ui,
                                        ui.max_rect().x_range(),
                                        ui.cursor().top(),
                                        p.line_hair,
                                    );
                                }
                                ui.horizontal_top(|ui| {
                                    ui.allocate_ui_with_layout(
                                        vec2(key_w, 0.0),
                                        Layout::top_down(Align::Min),
                                        |ui| {
                                            ui.set_width(key_w);
                                            ui.add_space(theme::SPACE_2);
                                            ui.add(
                                                egui::Label::new(theme::text_emphasis(
                                                    *keys,
                                                    p.text_primary,
                                                ))
                                                .wrap(),
                                            );
                                            ui.add_space(theme::SPACE_2);
                                        },
                                    );
                                    ui.vertical(|ui| {
                                        ui.add_space(theme::SPACE_2);
                                        ui.add(
                                            egui::Label::new(theme::text_body(
                                                *action,
                                                p.text_secondary,
                                            ))
                                            .wrap(),
                                        );
                                        ui.add_space(theme::SPACE_2);
                                    });
                                });
                            }
                        });
                    theme::snap_popup_size(ui);
                });
            });
        });
}
