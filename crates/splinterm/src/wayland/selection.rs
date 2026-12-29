//! Pure terminal selection, richer vi copy mode, copied-text, overlay-row,
//! and strictly allowlisted OSC 8 + plain-text URL interpretation.

use splinterm_core::SplintId;
use splinterm_protocol::{ActiveScreen, TerminalRow, TerminalSnapshot};

use crate::hints::is_allowed_url;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct CellPosition {
    pub(in crate::wayland) row: usize,
    pub(in crate::wayland) column: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SelectionEndpoint {
    pub(super) active_screen: ActiveScreen,
    pub(super) history_generation: u64,
    pub(super) row_id: u64,
    pub(super) column: usize,
}

/// Visual selection shape for mouse selection and vi copy mode (`v`, `V`, `Ctrl+V`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum SelectionKind {
    /// Character-wise linear selection (`v`, mouse drag).
    #[default]
    Character,
    /// Line-wise full-row selection (`V`).
    Line,
    /// Rectangular column-block selection (`Ctrl+V`).
    Block,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Selection {
    pub(super) anchor: SelectionEndpoint,
    pub(super) end: SelectionEndpoint,
    pub(super) kind: SelectionKind,
}

impl Selection {
    #[must_use]
    pub(super) const fn character(anchor: SelectionEndpoint, end: SelectionEndpoint) -> Self {
        Self {
            anchor,
            end,
            kind: SelectionKind::Character,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CopyModeState {
    pub(super) splint_id: SplintId,
    pub(super) incarnation: u64,
    pub(super) cursor: SelectionEndpoint,
    pub(super) anchor: Option<SelectionEndpoint>,
    pub(super) kind: SelectionKind,
    /// Set when the user pressed the first `g` of a `gg` motion.
    pub(super) pending_g: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CopyMotion {
    Left,
    Right,
    Up(usize),
    Down(usize),
    LineStart,
    FirstNonBlank,
    LineEnd,
    WordForward,
    WordBackward,
    WordEnd,
    DocumentTop,
    DocumentBottom,
    ViewportTop { top_row: usize },
    ViewportMiddle { top_row: usize, visible_rows: usize },
    ViewportBottom { top_row: usize, visible_rows: usize },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct CopyMoveOutcome {
    pub(super) moved: bool,
    pub(super) request_older: bool,
}

impl CopyModeState {
    pub(super) fn overlay_selection(self) -> Selection {
        match self.anchor {
            Some(anchor) => Selection {
                anchor,
                end: self.cursor,
                kind: self.kind,
            },
            None => Selection {
                anchor: self.cursor,
                end: self.cursor,
                kind: SelectionKind::Character,
            },
        }
    }

    #[cfg(test)]
    pub(super) fn begin_selection(&mut self) {
        self.toggle_selection_kind(SelectionKind::Character);
    }

    /// Starts or switches visual selection mode (`v`, `V`, `Ctrl+V`).
    /// Pressing the same visual mode key while already selecting in that mode
    /// cancels the selection while staying in copy mode (matching vi/tmux).
    pub(super) fn toggle_selection_kind(&mut self, kind: SelectionKind) {
        self.pending_g = false;
        if self.anchor.is_some() && self.kind == kind {
            self.anchor = None;
            self.kind = SelectionKind::Character;
        } else {
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
            self.kind = kind;
        }
    }

    pub(super) const fn selecting(self) -> bool {
        self.anchor.is_some()
    }

    /// Jumps the copy-mode cursor to `(row_id, column)` (used by `/` and `?` search).
    pub(super) fn jump_to(&mut self, row_id: u64, column: usize) -> bool {
        self.pending_g = false;
        let next = SelectionEndpoint {
            row_id,
            column,
            ..self.cursor
        };
        let moved = next != self.cursor;
        self.cursor = next;
        moved
    }
}

pub(super) fn copy_mode_enter(
    snapshot: &TerminalSnapshot,
    display: &TerminalSnapshot,
) -> Option<CopyModeState> {
    let row = usize::try_from(display.cursor_row)
        .ok()
        .filter(|row| *row < display.visible_rows.len())
        .unwrap_or_else(|| display.visible_rows.len().saturating_sub(1));
    let column = usize::try_from(display.cursor_column)
        .unwrap_or(0)
        .min(snapshot.columns.saturating_sub(1));
    Some(CopyModeState {
        splint_id: snapshot.splint_id,
        incarnation: snapshot.incarnation,
        cursor: selection_endpoint(display, CellPosition { row, column })?,
        anchor: None,
        kind: SelectionKind::Character,
        pending_g: false,
    })
}

pub(super) fn copy_mode_is_valid(snapshot: &TerminalSnapshot, state: CopyModeState) -> bool {
    state.splint_id == snapshot.splint_id
        && state.incarnation == snapshot.incarnation
        && state.cursor.active_screen == snapshot.active_screen
        && state.cursor.history_generation == snapshot.history_generation
        && loaded_row_position(snapshot, state.cursor.row_id).is_some()
        && state.anchor.is_none_or(|anchor| {
            anchor.active_screen == snapshot.active_screen
                && anchor.history_generation == snapshot.history_generation
                && loaded_row_position(snapshot, anchor.row_id).is_some()
        })
}

/// Returns the loaded row index (in `scrollback_rows + visible_rows`) of the
/// first visible row currently displayed in `display`.
pub(super) fn viewport_top_loaded_row(
    snapshot: &TerminalSnapshot,
    display: &TerminalSnapshot,
) -> usize {
    display
        .visible_rows
        .first()
        .and_then(|row| row.row_id)
        .and_then(|row_id| loaded_row_position(snapshot, row_id))
        .unwrap_or(snapshot.scrollback_rows.len())
}

pub(super) fn move_copy_cursor(
    snapshot: &TerminalSnapshot,
    state: &mut CopyModeState,
    motion: CopyMotion,
) -> CopyMoveOutcome {
    let Some(row) = loaded_row_position(snapshot, state.cursor.row_id) else {
        return CopyMoveOutcome::default();
    };
    let row_count = snapshot
        .scrollback_rows
        .len()
        .saturating_add(snapshot.visible_rows.len());
    if row_count == 0 || snapshot.columns == 0 {
        return CopyMoveOutcome::default();
    }
    let last_row = row_count - 1;
    let last_col = snapshot.columns - 1;
    let (next_row, next_column, request_older) = match motion {
        CopyMotion::Left => (row, state.cursor.column.saturating_sub(1), false),
        CopyMotion::Right => (
            row,
            state.cursor.column.saturating_add(1).min(last_col),
            false,
        ),
        CopyMotion::Up(lines) => {
            let next = row.saturating_sub(lines);
            (next, state.cursor.column, next == 0 && lines > row)
        }
        CopyMotion::Down(lines) => (
            row.saturating_add(lines).min(last_row),
            state.cursor.column,
            false,
        ),
        CopyMotion::LineStart => (row, 0, false),
        CopyMotion::FirstNonBlank => (row, first_non_blank_column(snapshot, row), false),
        CopyMotion::LineEnd => (row, last_col, false),
        CopyMotion::WordForward => {
            let (row, column) = word_forward(snapshot, (row, state.cursor.column));
            (row, column, false)
        }
        CopyMotion::WordBackward => {
            let (row, column) = word_backward(snapshot, (row, state.cursor.column));
            (row, column, false)
        }
        CopyMotion::WordEnd => {
            let (row, column) = word_end(snapshot, (row, state.cursor.column));
            (row, column, false)
        }
        CopyMotion::DocumentTop => (0, 0, snapshot.omitted_oldest_scrollback_rows > 0),
        CopyMotion::DocumentBottom => (last_row, first_non_blank_column(snapshot, last_row), false),
        CopyMotion::ViewportTop { top_row } => {
            let target = top_row.min(last_row);
            (target, first_non_blank_column(snapshot, target), false)
        }
        CopyMotion::ViewportMiddle {
            top_row,
            visible_rows,
        } => {
            let target = top_row.saturating_add(visible_rows / 2).min(last_row);
            (target, first_non_blank_column(snapshot, target), false)
        }
        CopyMotion::ViewportBottom {
            top_row,
            visible_rows,
        } => {
            let target = top_row
                .saturating_add(visible_rows.saturating_sub(1))
                .min(last_row);
            (target, first_non_blank_column(snapshot, target), false)
        }
    };
    let row_id = snapshot
        .scrollback_rows
        .iter()
        .chain(&snapshot.visible_rows)
        .nth(next_row)
        .and_then(|row| row.row_id);
    let Some(row_id) = row_id else {
        return CopyMoveOutcome {
            moved: false,
            request_older,
        };
    };
    let next = SelectionEndpoint {
        row_id,
        column: next_column,
        ..state.cursor
    };
    let moved = next != state.cursor;
    state.cursor = next;
    state.pending_g = false;
    CopyMoveOutcome {
        moved,
        request_older,
    }
}

fn first_non_blank_column(snapshot: &TerminalSnapshot, row: usize) -> usize {
    let Some(line) = snapshot
        .scrollback_rows
        .iter()
        .chain(&snapshot.visible_rows)
        .nth(row)
    else {
        return 0;
    };
    line.cells
        .iter()
        .take(snapshot.columns)
        .enumerate()
        .find_map(|(col, cell)| {
            (cell.spacer_remaining.is_none()
                && !cell.content.is_empty()
                && !cell.content.chars().all(char::is_whitespace))
            .then_some(col)
        })
        .unwrap_or(0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WordClass {
    Whitespace,
    Keyword,
    Punctuation,
}

fn word_class(snapshot: &TerminalSnapshot, (row, column): (usize, usize)) -> WordClass {
    let cell = snapshot
        .scrollback_rows
        .iter()
        .chain(&snapshot.visible_rows)
        .nth(row)
        .and_then(|row| row.cells.get(column));
    let Some(cell) = cell else {
        return WordClass::Whitespace;
    };
    if cell.spacer_remaining.is_some()
        || cell.content.is_empty()
        || cell.content.chars().all(char::is_whitespace)
    {
        return WordClass::Whitespace;
    }
    if cell
        .content
        .chars()
        .all(|character| character.is_alphanumeric() || character == '_')
    {
        WordClass::Keyword
    } else {
        WordClass::Punctuation
    }
}

fn is_spacer(snapshot: &TerminalSnapshot, (row, column): (usize, usize)) -> bool {
    snapshot
        .scrollback_rows
        .iter()
        .chain(&snapshot.visible_rows)
        .nth(row)
        .and_then(|row| row.cells.get(column))
        .is_some_and(|cell| cell.spacer_remaining.is_some())
}

fn next_cell(snapshot: &TerminalSnapshot, mut position: (usize, usize)) -> Option<(usize, usize)> {
    let row_count = snapshot.scrollback_rows.len() + snapshot.visible_rows.len();
    loop {
        let (row, column) = position;
        position = if column + 1 < snapshot.columns {
            (row, column + 1)
        } else if row + 1 < row_count {
            (row + 1, 0)
        } else {
            return None;
        };
        if !is_spacer(snapshot, position) {
            return Some(position);
        }
    }
}

fn previous_cell(
    snapshot: &TerminalSnapshot,
    mut position: (usize, usize),
) -> Option<(usize, usize)> {
    loop {
        let (row, column) = position;
        position = if let Some(column) = column.checked_sub(1) {
            (row, column)
        } else {
            (row.checked_sub(1)?, snapshot.columns - 1)
        };
        if !is_spacer(snapshot, position) {
            return Some(position);
        }
    }
}

fn word_forward(snapshot: &TerminalSnapshot, position: (usize, usize)) -> (usize, usize) {
    let mut cursor = position;
    let class = word_class(snapshot, cursor);
    if class != WordClass::Whitespace {
        loop {
            let Some(next) = next_cell(snapshot, cursor) else {
                return cursor;
            };
            if next.0 != cursor.0 || word_class(snapshot, next) != class {
                cursor = next;
                break;
            }
            cursor = next;
        }
    }
    while word_class(snapshot, cursor) == WordClass::Whitespace {
        let Some(next) = next_cell(snapshot, cursor) else {
            return cursor;
        };
        cursor = next;
    }
    cursor
}

fn word_backward(snapshot: &TerminalSnapshot, position: (usize, usize)) -> (usize, usize) {
    let mut cursor = position;
    loop {
        let Some(previous) = previous_cell(snapshot, cursor) else {
            return cursor;
        };
        cursor = previous;
        if word_class(snapshot, cursor) != WordClass::Whitespace {
            break;
        }
    }
    let class = word_class(snapshot, cursor);
    while let Some(previous) = previous_cell(snapshot, cursor) {
        if previous.0 != cursor.0 || word_class(snapshot, previous) != class {
            break;
        }
        cursor = previous;
    }
    cursor
}

fn word_end(snapshot: &TerminalSnapshot, position: (usize, usize)) -> (usize, usize) {
    let mut cursor = position;
    let class = word_class(snapshot, cursor);
    if class != WordClass::Whitespace {
        while let Some(next) = next_cell(snapshot, cursor) {
            if next.0 != cursor.0 || word_class(snapshot, next) != class {
                break;
            }
            cursor = next;
        }
        if cursor != position {
            return cursor;
        }
    }
    loop {
        let Some(next) = next_cell(snapshot, cursor) else {
            return cursor;
        };
        cursor = next;
        if word_class(snapshot, cursor) != WordClass::Whitespace {
            break;
        }
    }
    let class = word_class(snapshot, cursor);
    while let Some(next) = next_cell(snapshot, cursor) {
        if next.0 != cursor.0 || word_class(snapshot, next) != class {
            break;
        }
        cursor = next;
    }
    cursor
}

pub(super) fn selection_endpoint(
    snapshot: &TerminalSnapshot,
    position: CellPosition,
) -> Option<SelectionEndpoint> {
    let row_id = snapshot.visible_rows.get(position.row)?.row_id?;
    Some(SelectionEndpoint {
        active_screen: snapshot.active_screen,
        history_generation: snapshot.history_generation,
        row_id,
        column: position.column,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SelectionRange {
    start_row: usize,
    start_column: usize,
    end_row: usize,
    end_column: usize,
    kind: SelectionKind,
}

fn loaded_row_position(snapshot: &TerminalSnapshot, row_id: u64) -> Option<usize> {
    loaded_row_position_on(snapshot, &snapshot.visible_rows, row_id)
}

/// A row's position in the history cache followed by `screen`: the live
/// screen, or the one a holding viewport shows instead.
fn loaded_row_position_on(
    snapshot: &TerminalSnapshot,
    screen: &[TerminalRow],
    row_id: u64,
) -> Option<usize> {
    snapshot
        .scrollback_rows
        .iter()
        .chain(screen)
        .position(|row| row.row_id == Some(row_id))
}

fn selection_range(
    snapshot: &TerminalSnapshot,
    screen: &[TerminalRow],
    selection: Selection,
) -> Option<SelectionRange> {
    if selection.anchor.active_screen != snapshot.active_screen
        || selection.end.active_screen != snapshot.active_screen
        || selection.anchor.history_generation != snapshot.history_generation
        || selection.end.history_generation != snapshot.history_generation
    {
        return None;
    }
    let anchor_row = loaded_row_position_on(snapshot, screen, selection.anchor.row_id)?;
    let end_row = loaded_row_position_on(snapshot, screen, selection.end.row_id)?;
    let last_col = snapshot.columns.saturating_sub(1);
    match selection.kind {
        SelectionKind::Character => {
            let anchor = (anchor_row, selection.anchor.column);
            let end = (end_row, selection.end.column);
            let (start, end) = if anchor <= end {
                (anchor, end)
            } else {
                (end, anchor)
            };
            Some(SelectionRange {
                start_row: start.0,
                start_column: start.1,
                end_row: end.0,
                end_column: end.1,
                kind: SelectionKind::Character,
            })
        }
        SelectionKind::Line => Some(SelectionRange {
            start_row: anchor_row.min(end_row),
            start_column: 0,
            end_row: anchor_row.max(end_row),
            end_column: last_col,
            kind: SelectionKind::Line,
        }),
        SelectionKind::Block => Some(SelectionRange {
            start_row: anchor_row.min(end_row),
            start_column: selection.anchor.column.min(selection.end.column),
            end_row: anchor_row.max(end_row),
            end_column: selection
                .anchor
                .column
                .max(selection.end.column)
                .min(last_col),
            kind: SelectionKind::Block,
        }),
    }
}

pub(super) fn selection_display_bounds(
    snapshot: &TerminalSnapshot,
    screen: &[TerminalRow],
    display: &TerminalSnapshot,
    selection: Selection,
) -> Option<(CellPosition, CellPosition)> {
    let range = selection_range(snapshot, screen, selection)?;
    let mut selected = display
        .visible_rows
        .iter()
        .enumerate()
        .filter_map(|(display_row, row)| {
            let loaded_row = loaded_row_position_on(snapshot, screen, row.row_id?)?;
            (loaded_row >= range.start_row && loaded_row <= range.end_row)
                .then_some((display_row, loaded_row))
        });
    let first = selected.next()?;
    let last = selected.next_back().unwrap_or(first);
    match range.kind {
        SelectionKind::Character => Some((
            CellPosition {
                row: first.0,
                column: if first.1 == range.start_row {
                    range.start_column
                } else {
                    0
                },
            },
            CellPosition {
                row: last.0,
                column: if last.1 == range.end_row {
                    range.end_column
                } else {
                    snapshot.columns.saturating_sub(1)
                },
            },
        )),
        SelectionKind::Line => Some((
            CellPosition {
                row: first.0,
                column: 0,
            },
            CellPosition {
                row: last.0,
                column: snapshot.columns.saturating_sub(1),
            },
        )),
        SelectionKind::Block => Some((
            CellPosition {
                row: first.0,
                column: range.start_column,
            },
            CellPosition {
                row: last.0,
                column: range.end_column,
            },
        )),
    }
}

pub(super) fn transient_overlay_rows(
    row_count: usize,
    selection: Option<((usize, usize), (usize, usize))>,
    hovered_url: Option<((usize, usize), (usize, usize))>,
) -> Vec<bool> {
    let mut dirty = vec![false; row_count];
    let mut mark = |start: usize, end: usize| {
        let start = start.min(row_count);
        let end = end.saturating_add(1).min(row_count);
        dirty[start..end].fill(true);
    };
    if let Some((start, end)) = selection {
        mark(start.0, end.0);
    }
    if let Some((start, end)) = hovered_url {
        mark(start.0, end.0);
    }
    dirty
}

pub(super) fn selection_is_retained(
    snapshot: &TerminalSnapshot,
    screen: &[TerminalRow],
    selection: Selection,
) -> bool {
    selection_range(snapshot, screen, selection).is_some()
}

/// The text of `selection`, one line per terminal line.
///
/// - [`SelectionKind::Character`] and [`SelectionKind::Line`] join soft-wrapped
///   rows on the normal screen (Plan 0074).
/// - [`SelectionKind::Block`] extracts `[start_column..=end_column]` from each
///   row in `start_row..=end_row`, trimming trailing spaces per row and always
///   separating rows with `\n`.
pub(super) fn selection_text(
    snapshot: &TerminalSnapshot,
    screen: &[TerminalRow],
    selection: Selection,
) -> Option<String> {
    let range = selection_range(snapshot, screen, selection)?;
    let rows = snapshot.scrollback_rows.iter().chain(screen);
    let joins =
        range.kind != SelectionKind::Block && snapshot.active_screen != ActiveScreen::Alternate;
    let mut output = String::new();
    for (row_index, row) in rows
        .enumerate()
        .skip(range.start_row)
        .take(range.end_row.saturating_sub(range.start_row) + 1)
    {
        let (first, last) = match range.kind {
            SelectionKind::Block => (range.start_column, range.end_column),
            SelectionKind::Line => (0, snapshot.columns.saturating_sub(1)),
            SelectionKind::Character => (
                if row_index == range.start_row {
                    range.start_column
                } else {
                    0
                },
                if row_index == range.end_row {
                    range.end_column
                } else {
                    snapshot.columns.saturating_sub(1)
                },
            ),
        };
        let wraps = joins && row_soft_wraps(row);
        let cells = row.cells.iter().take(last.saturating_add(1)).skip(first);
        let cells: Vec<_> = cells
            .filter(|cell| cell.spacer_remaining.is_none())
            .collect();
        let kept = if wraps {
            cells.len()
                - cells
                    .iter()
                    .rev()
                    .take_while(|cell| cell.content.is_empty())
                    .count()
        } else {
            cells.len()
        };
        let mut line = String::new();
        for cell in &cells[..kept] {
            line.push_str(if cell.content.is_empty() {
                " "
            } else {
                &cell.content
            });
        }
        if wraps && row_index != range.end_row {
            output.push_str(&line);
        } else {
            output.push_str(line.trim_end_matches(' '));
            if row_index != range.end_row {
                output.push('\n');
            }
        }
    }
    Some(output)
}

/// Whether the terminal soft-wrapped `row` into the next: an autowrap
/// clears the row's hard linebreak, and a row with no content never joins,
/// as in the terminal's own reflow.
fn row_soft_wraps(row: &TerminalRow) -> bool {
    !row.linebreak && row.cells.iter().any(|cell| !cell.content.is_empty())
}

/// Resolves an OSC 8 explicit hyperlink or plain-text URL under `position`,
/// strictly gated by [`crate::hints::is_allowed_url`] (`http://`, `https://`,
/// and `mailto:` only).
pub(super) fn url_at(
    snapshot: &TerminalSnapshot,
    position: CellPosition,
) -> Option<(CellPosition, CellPosition, String)> {
    let row = snapshot.visible_rows.get(position.row)?;
    // 1. Explicit OSC 8 hyperlink span takes precedence and is strictly allowlisted.
    if let Some(run) = row.hyperlinks.iter().find(|run| {
        position.column >= run.start_column
            && position.column < run.start_column.saturating_add(run.length)
    }) {
        let entry = snapshot
            .hyperlinks
            .iter()
            .find(|entry| entry.hyperlink_id == run.hyperlink_id)?;
        if !is_allowed_url(&entry.uri) {
            return None;
        }
        let end_column = run
            .start_column
            .saturating_add(run.length.saturating_sub(1))
            .min(snapshot.columns.saturating_sub(1));
        return Some((
            CellPosition {
                row: position.row,
                column: run.start_column,
            },
            CellPosition {
                row: position.row,
                column: end_column,
            },
            entry.uri.clone(),
        ));
    }

    // 2. Fallback plain-text URL detection, strictly validated with is_allowed_url.
    let mut text = String::new();
    let mut columns = Vec::new();
    for (column, cell) in row.cells.iter().take(snapshot.columns).enumerate() {
        if cell.spacer_remaining.is_some() {
            continue;
        }
        for character in cell.content.chars() {
            columns.push(column);
            text.push(character);
        }
    }
    let byte_at = text
        .char_indices()
        .zip(columns.iter().copied())
        .find_map(|((byte, _), column)| (column == position.column).then_some(byte))?;
    let is_url_char = |character: char| {
        !character.is_whitespace() && !matches!(character, '<' | '>' | '"' | '\'')
    };
    let start = text[..byte_at]
        .char_indices()
        .rev()
        .find_map(|(index, character)| {
            (!is_url_char(character)).then_some(index + character.len_utf8())
        })
        .unwrap_or(0);
    let end = text[byte_at..]
        .char_indices()
        .find_map(|(index, character)| (!is_url_char(character)).then_some(byte_at + index))
        .unwrap_or(text.len());
    let candidate = text[start..end].trim_end_matches(['.', ',', ')', ']', '}', ';', ':']);
    if !is_allowed_url(candidate) {
        return None;
    }
    let start_char = text[..start].chars().count();
    let end_char = start_char + candidate.chars().count().saturating_sub(1);
    Some((
        CellPosition {
            row: position.row,
            column: *columns.get(start_char)?,
        },
        CellPosition {
            row: position.row,
            column: *columns.get(end_char)?,
        },
        candidate.to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use splinterm_protocol::{
        CellAttributes, ColorSource, TerminalCell, TerminalHyperlink, TerminalHyperlinkRun,
        TerminalInputModes, UnderlineStyle,
    };

    use super::*;

    fn make_cell(ch: &str) -> TerminalCell {
        TerminalCell {
            content: ch.to_owned(),
            spacer_remaining: None,
            attributes: CellAttributes {
                bold: false,
                dim: false,
                italic: false,
                underline: UnderlineStyle::None,
                underline_color_source: ColorSource::Default,
                underline_color: 0,
                strikethrough: false,
                blink: false,
                conceal: false,
                reverse: false,
                foreground_source: ColorSource::Default,
                foreground: 0,
                background_source: ColorSource::Default,
                background: 0,
            },
        }
    }

    fn make_row(id: u64, cols: usize, text: &str) -> TerminalRow {
        let mut cells = vec![make_cell(""); cols];
        for (i, ch) in text.chars().take(cols).enumerate() {
            cells[i] = make_cell(&ch.to_string());
        }
        TerminalRow {
            row_id: Some(id),
            linebreak: true,
            cells,
            prompt_mark: None,
            hyperlinks: Vec::new(),
        }
    }

    fn make_snapshot(scrollback: &[&str], visible: &[&str], cols: usize) -> TerminalSnapshot {
        let mut next_id = 1_u64;
        let scrollback_rows = scrollback
            .iter()
            .map(|line| {
                let row = make_row(next_id, cols, line);
                next_id += 1;
                row
            })
            .collect::<Vec<_>>();
        let visible_rows = visible
            .iter()
            .map(|line| {
                let row = make_row(next_id, cols, line);
                next_id += 1;
                row
            })
            .collect::<Vec<_>>();
        TerminalSnapshot {
            splint_id: SplintId::new(),
            incarnation: 1,
            revision: 1,
            columns: cols,
            rows: visible_rows.len(),
            cursor_column: 0,
            cursor_row: 0,
            cursor_deferred_wrap: false,
            title: String::new(),
            input_modes: TerminalInputModes {
                application_cursor: false,
                application_keypad: false,
                kitty_keyboard: 0,
                focus_reporting: false,
                bracketed_paste: false,
                cursor_visible: true,
                cursor_blink: true,
                mouse_tracking: splinterm_protocol::MouseTracking::None,
                sgr_mouse: false,
            },
            active_screen: ActiveScreen::Normal,
            palette: vec![0; 256],
            default_colors: [0x00ff_ffff, 0, 0x00ff_ffff],
            visible_rows,
            history_generation: 1,
            oldest_available_scrollback_row_id: Some(1),
            newest_available_scrollback_row_id: Some(u64::try_from(scrollback.len()).unwrap()),
            available_scrollback_rows: scrollback.len(),
            omitted_oldest_scrollback_rows: 0,
            scrollback_rows,
            images: None,
            prompt_state: None,
            cwd: None,
            progress: None,
            hyperlinks: Vec::new(),
            exited_code: None,
            exited_signal: None,
        }
    }

    #[test]
    fn vi_copy_mode_line_and_block_selections_extract_exact_text() {
        let snap = make_snapshot(&[], &["  alpha 111", "  bravo 222", "  charlie 333"], 16);
        let mut state = copy_mode_enter(&snap, &snap).unwrap();

        // Line mode (`V`) from row 0..=1 selects full lines.
        state.toggle_selection_kind(SelectionKind::Line);
        move_copy_cursor(&snap, &mut state, CopyMotion::Down(1));
        assert_eq!(
            selection_text(&snap, &snap.visible_rows, state.overlay_selection()).as_deref(),
            Some("  alpha 111\n  bravo 222")
        );

        // Block mode (`Ctrl+V`) selects columns 2..=6 across rows 0..=2.
        state.cursor = selection_endpoint(&snap, CellPosition { row: 0, column: 2 }).unwrap();
        state.anchor = None;
        state.toggle_selection_kind(SelectionKind::Block);
        state.cursor = selection_endpoint(&snap, CellPosition { row: 2, column: 6 }).unwrap();
        assert_eq!(
            selection_text(&snap, &snap.visible_rows, state.overlay_selection()).as_deref(),
            Some("alpha\nbravo\ncharl")
        );
    }

    #[test]
    fn vi_copy_mode_motions_gg_g_h_m_l_and_caret_move_accurately() {
        let snap = make_snapshot(
            &["hist-0", "  hist-1"],
            &["  vis-0", "   vis-1", "    vis-2", " vis-3"],
            16,
        );
        let mut state = copy_mode_enter(&snap, &snap).unwrap();
        let top_row = viewport_top_loaded_row(&snap, &snap);
        assert_eq!(top_row, 2);

        // `^` moves to first non-blank on current row ("  vis-0" -> col 2).
        move_copy_cursor(&snap, &mut state, CopyMotion::FirstNonBlank);
        assert_eq!(state.cursor.row_id, 3);
        assert_eq!(state.cursor.column, 2);

        // `gg` jumps to top of loaded scrollback.
        move_copy_cursor(&snap, &mut state, CopyMotion::DocumentTop);
        assert_eq!(state.cursor.row_id, 1);
        assert_eq!(state.cursor.column, 0);

        // `G` jumps to bottom row's first non-blank (" vis-3" -> row_id 6, col 1).
        move_copy_cursor(&snap, &mut state, CopyMotion::DocumentBottom);
        assert_eq!(state.cursor.row_id, 6);
        assert_eq!(state.cursor.column, 1);

        // `H`, `M`, `L` jump to viewport top, middle, bottom.
        move_copy_cursor(&snap, &mut state, CopyMotion::ViewportTop { top_row });
        assert_eq!(state.cursor.row_id, 3);
        assert_eq!(state.cursor.column, 2);

        move_copy_cursor(
            &snap,
            &mut state,
            CopyMotion::ViewportMiddle {
                top_row,
                visible_rows: 4,
            },
        );
        assert_eq!(state.cursor.row_id, 5);
        assert_eq!(state.cursor.column, 4);

        move_copy_cursor(
            &snap,
            &mut state,
            CopyMotion::ViewportBottom {
                top_row,
                visible_rows: 4,
            },
        );
        assert_eq!(state.cursor.row_id, 6);
        assert_eq!(state.cursor.column, 1);
    }

    #[test]
    fn osc8_and_plain_url_detection_strictly_enforce_allowlist() {
        let mut snap = make_snapshot(&[], &["click safe  or bad  or mailto:hi@example.com"], 60);
        snap.hyperlinks = vec![
            TerminalHyperlink {
                hyperlink_id: 1,
                id: None,
                uri: "https://splinterm.dev/docs".to_owned(),
            },
            TerminalHyperlink {
                hyperlink_id: 2,
                id: None,
                uri: "file:///etc/passwd".to_owned(),
            },
        ];
        snap.visible_rows[0].hyperlinks = vec![
            TerminalHyperlinkRun {
                start_column: 6,
                length: 4,
                hyperlink_id: 1,
            },
            TerminalHyperlinkRun {
                start_column: 15,
                length: 3,
                hyperlink_id: 2,
            },
        ];

        let allowed = url_at(&snap, CellPosition { row: 0, column: 7 }).unwrap();
        assert_eq!(allowed.2, "https://splinterm.dev/docs");
        assert_eq!(allowed.0.column, 6);
        assert_eq!(allowed.1.column, 9);

        // Disallowed OSC 8 scheme (`file://`) is rejected.
        assert_eq!(url_at(&snap, CellPosition { row: 0, column: 16 }), None);

        // Plain-text `mailto:` is allowed.
        let mailto = url_at(&snap, CellPosition { row: 0, column: 26 }).unwrap();
        assert_eq!(mailto.2, "mailto:hi@example.com");
    }
}
