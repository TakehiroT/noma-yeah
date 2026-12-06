//! Keyboard cell cursor shared by both track sheets (§6.3). Each table is one
//! Tab stop: the arrows move between its cells, Space toggles the row's
//! selection, Shift+Up/Down extends it, and Enter or F2 edits the cell.

use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Range;

use egui::{
    vec2, Align, EventFilter, Id, Key, Layout, Modifiers, Rect, Response, Sense, Ui, UiBuilder,
};

use super::theme;
use egui::style::ScrollAnimation;

/// A table cell: the row's key and the column's index.
pub(super) type Cell<K> = (K, usize);

/// Which cell of a table takes the keyboard focus (a roving tab stop).
#[derive(Debug)]
pub(super) struct GridState<K> {
    /// Where the keyboard or the last click left the cursor.
    pub cursor: Option<Cell<K>>,
    /// The cell that is the Tab stop this frame.
    stop: Option<Cell<K>>,
    /// The widget drawn as the Tab stop last frame.
    stop_widget: Option<(Cell<K>, Id)>,
    /// The cursor moved: the new cell takes the focus once it is drawn.
    follow: bool,
    /// A click put the cursor there: the cell is under the pointer, so the table does not
    /// scroll to it, or the second press of a double click lands on another row.
    clicked: bool,
    /// The cursor row's place in the table, for when that row goes away.
    index: usize,
}

impl<K> Default for GridState<K> {
    fn default() -> Self {
        Self {
            cursor: None,
            stop: None,
            stop_widget: None,
            follow: false,
            clicked: false,
            index: 0,
        }
    }
}

/// What one key press asks of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GridKey {
    Move(Step),
    /// Shift+Up or Shift+Down: move, and extend the selection to the new row.
    Extend(isize),
    /// Space: toggle the row's selection.
    Toggle,
    /// Enter or F2: edit the cell.
    Edit,
}

/// One cursor movement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Rows(isize),
    Cols(isize),
    RowStart,
    RowEnd,
    First,
    Last,
}

/// Rows a Page Up or Page Down moves.
const PAGE_ROWS: isize = 10;

impl<K: Copy + PartialEq> GridState<K> {
    /// The cell that has the keyboard focus, when it is this table's.
    pub(super) fn focused(&self, ui: &Ui) -> Option<Cell<K>> {
        let (cell, id) = self.stop_widget?;
        ui.memory(|memory| memory.has_focus(id)).then_some(cell)
    }

    /// Keeps the cursor on a row that exists. When its row went away (removed with
    /// Delete or the trash button, filtered out by an edit), the row now in its place
    /// takes the cursor and, if the table had the focus, the focus too.
    pub(super) fn retain(&mut self, rows: &[K], ctx: &egui::Context) {
        let Some((row, col)) = self.cursor else {
            return;
        };
        if let Some(index) = rows.iter().position(|key| *key == row) {
            self.index = index;
            return;
        }
        let had_focus = self.follow || self.has_focus(ctx);
        self.cursor = rows
            .get(self.index.min(rows.len().saturating_sub(1)))
            .map(|key| (*key, col));
        self.follow = had_focus && self.cursor.is_some();
        self.clicked = false;
    }

    /// Whether a cell of this table has the keyboard focus (global shortcuts yield to it).
    pub(super) fn has_focus(&self, ctx: &egui::Context) -> bool {
        self.stop_widget
            .is_some_and(|(_, id)| ctx.memory(|memory| memory.has_focus(id)))
    }

    /// Reads this frame's keys for the focused cell. Arrows stop moving egui's
    /// focus. A cell that is a button (`native_enter`) keeps Enter for itself.
    pub(super) fn read_keys(&self, ui: &Ui, native_enter: bool) -> Vec<GridKey> {
        let Some((_, id)) = self.stop_widget else {
            return Vec::new();
        };
        let arrows = EventFilter {
            horizontal_arrows: true,
            vertical_arrows: true,
            escape: true,
            ..Default::default()
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(id, arrows));
        // The filter only holds from the second frame of focus: in the first, egui has
        // already read an arrow as a focus move and Esc as a focus release. Undo both.
        let escaped = ui.input(|input| input.key_pressed(Key::Escape));
        let mut keys = Vec::new();
        ui.input_mut(|input| {
            // `consume_key` ignores an unrequested Shift, so Shift+arrow goes first.
            for (key, rows) in [(Key::ArrowUp, -1), (Key::ArrowDown, 1)] {
                while input.consume_key(Modifiers::SHIFT, key) {
                    keys.push(GridKey::Extend(rows));
                }
            }
            for (modifiers, key, step) in [
                (Modifiers::COMMAND, Key::Home, Step::First),
                (Modifiers::COMMAND, Key::End, Step::Last),
                (Modifiers::NONE, Key::ArrowUp, Step::Rows(-1)),
                (Modifiers::NONE, Key::ArrowDown, Step::Rows(1)),
                (Modifiers::NONE, Key::ArrowLeft, Step::Cols(-1)),
                (Modifiers::NONE, Key::ArrowRight, Step::Cols(1)),
                (Modifiers::NONE, Key::PageUp, Step::Rows(-PAGE_ROWS)),
                (Modifiers::NONE, Key::PageDown, Step::Rows(PAGE_ROWS)),
                (Modifiers::NONE, Key::Home, Step::RowStart),
                (Modifiers::NONE, Key::End, Step::RowEnd),
            ] {
                while input.consume_key(modifiers, key) {
                    keys.push(GridKey::Move(step));
                }
            }
            if input.consume_key(Modifiers::NONE, Key::Space) {
                keys.push(GridKey::Toggle);
            }
            if input.consume_key(Modifiers::NONE, Key::F2)
                || (!native_enter && input.consume_key(Modifiers::NONE, Key::Enter))
            {
                keys.push(GridKey::Edit);
            }
        });
        let moved = keys
            .iter()
            .any(|key| matches!(key, GridKey::Move(_) | GridKey::Extend(_)));
        ui.memory_mut(|memory| {
            if moved {
                memory.move_focus(egui::FocusDirection::None);
            }
            if escaped {
                memory.request_focus(id);
            }
        });
        keys
    }

    /// Picks this frame's Tab stop among the drawn rows: the cursor's cell when
    /// its row is drawn or the keyboard just moved it, else the first drawn row.
    pub(super) fn begin_frame(&mut self, drawn: impl IntoIterator<Item = K>, columns: usize) {
        let mut drawn = drawn.into_iter().peekable();
        let first = drawn.peek().copied();
        let cursor = self
            .cursor
            .map(|(row, col)| (row, col.min(columns.saturating_sub(1))));
        self.stop = match cursor {
            Some(cell) if self.follow || drawn.any(|row| row == cell.0) => Some(cell),
            _ => first.map(|row| (row, cursor.map_or(0, |(_, col)| col))),
        };
        self.stop_widget = None;
    }

    /// Only the Tab stop is focusable; the other cells still take clicks.
    pub(super) fn sense(&self, cell: Cell<K>) -> Sense {
        if self.stop == Some(cell) {
            Sense::click()
        } else {
            Sense::CLICK
        }
    }

    /// Records a drawn cell; the Tab stop takes the focus the keyboard or a click sent to it.
    pub(super) fn register(&mut self, cell: Cell<K>, response: &Response) {
        if response.clicked() {
            self.move_to(cell);
            self.clicked = true;
        }
        if self.stop != Some(cell) {
            return;
        }
        self.stop_widget = Some((cell, response.id));
        // A clipped widget cannot hold the focus; wait until the row has scrolled in.
        if self.follow && response.interact_rect.is_positive() {
            response.request_focus();
            self.follow = false;
        }
    }

    /// Moves the cursor; the cell takes the focus and scrolls into view when drawn.
    pub(super) fn move_to(&mut self, cell: Cell<K>) {
        self.cursor = Some(cell);
        self.follow = true;
        self.clicked = false;
    }

    /// The row the keyboard just moved to, which the table scrolls into view.
    pub(super) fn following(&self) -> Option<K> {
        (self.follow && !self.clicked).then_some(self.cursor?.0)
    }

    /// Whether the focus is in the cell a click put the cursor on, which keeps the rows
    /// where they are under the pointer.
    pub(super) fn holds_clicked_cell(&mut self, ctx: &egui::Context) -> bool {
        if self.clicked && !self.has_focus(ctx) {
            // A click can focus its cell on the next frame. Once that focus has left
            // the table, returning with Tab should scroll the row into view again.
            self.clicked = self.follow;
            return false;
        }
        self.clicked
    }
}

/// The rows of a scrolled list whose rows differ in height (notes, failures, open
/// details). Only the rows in view are laid out, at offsets summed from their
/// measured heights; a row not drawn yet counts as `estimate(index)`. So 1000
/// tracks cost what the dozen in view cost (B9). `draw(ui, visible, index)` draws
/// row `index` into its own `ui`; `visible` is the range of rows in view. One more
/// row is drawn past each edge so Tab and Shift+Tab can reach it, and egui scrolls
/// the row in when it takes the focus. `still` keeps the rows where they are while the
/// focus is in a row a click focused.
///
/// The rows scroll in `area`, or with no `area` in the scroll area `ui` is in, which
/// scrolls more than the rows (a confirmation that scrolls as one): what it shows of
/// them is then the part of `ui` its clip leaves in view.
#[allow(clippy::too_many_arguments)]
pub(super) fn show_measured_rows<K: Copy + Eq + Hash + std::fmt::Debug>(
    ui: &mut Ui,
    area: Option<egui::ScrollArea>,
    keys: &[K],
    heights: &mut HashMap<K, f32>,
    estimate: impl Fn(usize) -> f32,
    scroll_to: Option<usize>,
    still: bool,
    mut draw: impl FnMut(&mut Ui, &Range<usize>, usize),
) {
    let line = theme::palette(ui.ctx()).line_hair;
    let row_heights: Vec<f32> = keys
        .iter()
        .enumerate()
        .map(|(index, key)| heights.get(key).copied().unwrap_or_else(|| estimate(index)))
        .collect();
    let mut tops = Vec::with_capacity(row_heights.len());
    let mut total = 0.0;
    for height in &row_heights {
        tops.push(total);
        total += height;
    }
    let mut lay_out = |ui: &mut Ui, viewport: Rect| {
        let origin = ui.max_rect().min;
        let width = ui.available_width();
        ui.set_height(total);
        let rect_of = |index: usize| {
            Rect::from_min_size(
                origin + vec2(0.0, tops[index]),
                vec2(width, row_heights[index]),
            )
        };
        let start = tops
            .iter()
            .zip(&row_heights)
            .position(|(top, height)| top + height > viewport.min.y)
            .unwrap_or(keys.len());
        let end = start + tops[start..].partition_point(|top| *top < viewport.max.y);
        // A row the keyboard moved to scrolls into view before it is drawn.
        if let Some(target) = scroll_to.filter(|target| *target < keys.len()) {
            let visible = Rect::from_min_size(origin + viewport.min.to_vec2(), viewport.size());
            if !visible.contains_rect(rect_of(target)) {
                ui.scroll_to_rect_animation(rect_of(target), None, ScrollAnimation::none());
            }
        }
        let visible = start..end;
        let focused = ui.memory(|memory| memory.focused());
        let list_id = ui.unique_id();
        let mut remeasured = false;
        for index in start.saturating_sub(1)..(end + 1).min(keys.len()) {
            let rect = rect_of(index);
            if index > 0 {
                theme::hline_hair(ui, rect.x_range(), rect.top(), line);
            }
            let mut row_ui = ui.new_child(
                UiBuilder::new()
                    // An explicit id: an auto id would shift with the rows above, and the
                    // focused widget in this row would lose the focus when they scroll out.
                    .scope_id(list_id.with(("measured-row", keys[index])))
                    .max_rect(rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            draw(&mut row_ui, &visible, index);
            let measured = row_ui.min_rect().height();
            remeasured |= (measured - row_heights[index]).abs() > 0.5;
            heights.insert(keys[index], measured);
            // egui's Tab skips a widget it cannot see, so focus in the first or last
            // row in view brings the next row in: Tab then reaches the rows beyond. A
            // field of the narrow inspector over the row is on another layer, not in it.
            let holds_focus = focused
                .and_then(|id| ui.ctx().read_response(id))
                .is_some_and(|response| {
                    response.layer_id == ui.layer_id() && rect.contains(response.rect.center())
                });
            if holds_focus && !still && end - start >= 3 {
                if index + 1 == end && end < keys.len() {
                    ui.scroll_to_rect_animation(rect_of(end), None, ScrollAnimation::none());
                } else if index == start && start > 0 {
                    ui.scroll_to_rect_animation(rect_of(start - 1), None, ScrollAnimation::none());
                }
            }
        }
        if remeasured {
            // Lay the rows out again at their real heights before this frame is shown.
            ui.ctx().request_discard("measured row heights");
        }
    };
    match area {
        Some(area) => {
            area.show_viewport(ui, lay_out);
        }
        None => {
            let viewport = ui.clip_rect().translate(-ui.max_rect().min.to_vec2());
            lay_out(ui, viewport);
        }
    }
}

/// Where `step` takes the cursor at `(row, col)` in a `rows` × `cols` table.
pub(super) fn step(
    (row, col): (usize, usize),
    step: Step,
    rows: usize,
    cols: usize,
) -> (usize, usize) {
    let last_row = rows.saturating_sub(1);
    let last_col = cols.saturating_sub(1);
    let offset = |at: usize, by: isize, last: usize| at.saturating_add_signed(by).min(last);
    match step {
        Step::Rows(by) => (offset(row, by, last_row), col.min(last_col)),
        Step::Cols(by) => (row.min(last_row), offset(col, by, last_col)),
        Step::RowStart => (row.min(last_row), 0),
        Step::RowEnd => (row.min(last_row), last_col),
        Step::First => (0, col.min(last_col)),
        Step::Last => (last_row, col.min(last_col)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_stay_inside_the_table_at_every_edge() {
        let (rows, cols) = (3, 4);
        assert_eq!(step((0, 0), Step::Rows(-1), rows, cols), (0, 0));
        assert_eq!(step((2, 3), Step::Rows(1), rows, cols), (2, 3));
        assert_eq!(step((1, 0), Step::Cols(-1), rows, cols), (1, 0));
        assert_eq!(step((1, 3), Step::Cols(1), rows, cols), (1, 3));
        assert_eq!(step((1, 1), Step::Rows(10), rows, cols), (2, 1));
        assert_eq!(step((2, 1), Step::Rows(-10), rows, cols), (0, 1));
        assert_eq!(step((1, 2), Step::RowStart, rows, cols), (1, 0));
        assert_eq!(step((1, 2), Step::RowEnd, rows, cols), (1, 3));
        assert_eq!(step((2, 2), Step::First, rows, cols), (0, 2));
        assert_eq!(step((0, 2), Step::Last, rows, cols), (2, 2));
        // A row or column that went away since the cursor was set is clamped back in.
        assert_eq!(step((5, 9), Step::Cols(0), rows, cols), (2, 3));
    }

    #[test]
    fn the_tab_stop_follows_the_cursor_or_falls_back_to_the_first_drawn_row() {
        let mut grid = GridState::<u32>::default();
        grid.begin_frame([4, 5, 6], 3);
        assert_eq!(grid.stop, Some((4, 0)), "no cursor: first drawn row");

        grid.cursor = Some((5, 2));
        grid.begin_frame([4, 5, 6], 3);
        assert_eq!(grid.stop, Some((5, 2)), "cursor row is drawn");

        grid.begin_frame([7, 8], 3);
        assert_eq!(
            grid.stop,
            Some((7, 2)),
            "cursor scrolled away: first drawn row"
        );

        grid.move_to((9, 7));
        grid.begin_frame([7, 8], 3);
        assert_eq!(grid.stop, Some((9, 2)), "a key move waits for its row");
        assert_eq!(grid.following(), Some(9));
    }
}
