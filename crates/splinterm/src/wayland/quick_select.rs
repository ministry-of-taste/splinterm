//! Quick-Select / Hint modal state and terminal-snapshot row adapter.
//!
//! Scans visible rows (plus OSC 8 hyperlinks) with [`crate::hints::scan_visible_rows`],
//! filters hints incrementally as the user types prefix keys, and resolves exact
//! matches into copy, controlled-pane paste (Shift+label), or strictly allowlisted
//! URL open (Ctrl+label on an allowlisted URL).

use std::collections::HashMap;

use splinterm_protocol::TerminalSnapshot;

use crate::{
    hints::{
        HintCell, HintMatch, HintPrefixMatch, HintRow, HintScannerConfig, is_allowed_url,
        match_hint_prefix, scan_visible_rows,
    },
    renderer::HintBadge,
};

/// Outcome of pressing a key while Quick-Select hint mode is open.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum QuickSelectOutcome {
    /// Typed prefix updated (or no-op); redraw hints.
    Redraw,
    /// Modal cancelled (Escape or empty match set).
    Cancel,
    /// Copy matched text to the Wayland clipboard.
    Copy(String),
    /// Paste matched text into the focused controlled pane (Shift+label).
    Paste(String),
    /// Open a strictly allowlisted URL (`http://`, `https://`, `mailto:`).
    OpenUrl(String),
}

/// Active Quick-Select hint modal state for the focused pane.
#[derive(Clone, Debug)]
pub(super) struct QuickSelectState {
    pub(super) hints: Vec<HintMatch>,
    pub(super) typed_prefix: String,
}

impl QuickSelectState {
    /// Scans `display` visible rows and builds a Quick-Select state if at least
    /// one hint target is present.
    #[must_use]
    pub(super) fn scan(display: &TerminalSnapshot, config: &HintScannerConfig) -> Option<Self> {
        let hints = scan_snapshot_hints(display, config);
        if hints.is_empty() {
            return None;
        }
        Some(Self {
            hints,
            typed_prefix: String::new(),
        })
    }

    /// Removes the last typed prefix character, returning whether state changed.
    pub(super) fn backspace(&mut self) -> bool {
        self.typed_prefix.pop().is_some()
    }

    /// Feeds one typed ASCII character (lowercased) with `shift` / `ctrl` intent.
    ///
    /// - Plain label -> [`QuickSelectOutcome::Copy`]
    /// - Shift + label -> [`QuickSelectOutcome::Paste`]
    /// - Ctrl + label on an allowlisted URL -> [`QuickSelectOutcome::OpenUrl`]
    ///   (falls back to [`QuickSelectOutcome::Copy`] for non-URLs or disallowed schemes)
    pub(super) fn push_char(&mut self, ch: char, shift: bool, ctrl: bool) -> QuickSelectOutcome {
        let lower = ch.to_ascii_lowercase();
        if !(lower.is_ascii_lowercase() || lower.is_ascii_digit()) {
            return QuickSelectOutcome::Redraw;
        }
        let mut candidate = self.typed_prefix.clone();
        candidate.push(lower);
        match match_hint_prefix(&self.hints, &candidate) {
            HintPrefixMatch::Exact(index) => {
                let Some(matched) = self.hints.get(index) else {
                    return QuickSelectOutcome::Cancel;
                };
                if shift {
                    QuickSelectOutcome::Paste(matched.text.clone())
                } else if ctrl && matched.kind.is_url() && is_allowed_url(&matched.text) {
                    QuickSelectOutcome::OpenUrl(matched.text.clone())
                } else {
                    QuickSelectOutcome::Copy(matched.text.clone())
                }
            }
            HintPrefixMatch::Prefix { .. } => {
                self.typed_prefix = candidate;
                QuickSelectOutcome::Redraw
            }
            HintPrefixMatch::NoMatch => QuickSelectOutcome::Redraw,
        }
    }

    /// Builds [`HintBadge`] entries for all hints matching the current typed prefix.
    #[must_use]
    pub(super) fn badges(&self) -> Vec<HintBadge<'_>> {
        let prefix_len = self.typed_prefix.chars().count();
        let mut badges = Vec::new();
        for hint in &self.hints {
            if !self.typed_prefix.is_empty() && !hint.label.starts_with(&self.typed_prefix) {
                continue;
            }
            let Some(first_span) = hint.spans.first() else {
                continue;
            };
            let span_columns =
                u32::try_from(first_span.end_col.saturating_sub(first_span.start_col)).unwrap_or(0);
            badges.push(HintBadge {
                label: &hint.label,
                column: u32::try_from(first_span.start_col).unwrap_or(0),
                row: u32::try_from(first_span.row).unwrap_or(0),
                span_columns,
                matched_prefix_len: prefix_len,
                highlighted: !self.typed_prefix.is_empty(),
            });
        }
        badges
    }
}

/// Adapts [`TerminalSnapshot::visible_rows`] (including OSC 8 hyperlinks and soft-wrap
/// flags) into [`crate::hints::scan_visible_rows`].
#[must_use]
pub(super) fn scan_snapshot_hints(
    display: &TerminalSnapshot,
    config: &HintScannerConfig,
) -> Vec<HintMatch> {
    let hyperlink_map: HashMap<u32, &str> = display
        .hyperlinks
        .iter()
        .map(|entry| (entry.hyperlink_id, entry.uri.as_str()))
        .collect();

    let mut per_row_cells: Vec<Vec<HintCell<'_>>> = Vec::with_capacity(display.visible_rows.len());
    let mut wrapped_flags: Vec<bool> = Vec::with_capacity(display.visible_rows.len());

    let mut previous_wrapped = false;
    for row in &display.visible_rows {
        let mut row_cells = Vec::with_capacity(row.cells.len().min(display.columns));
        let mut run_index = 0usize;
        for (col, cell) in row.cells.iter().take(display.columns).enumerate() {
            while let Some(run) = row.hyperlinks.get(run_index) {
                if col >= run.start_column.saturating_add(run.length) {
                    run_index += 1;
                } else {
                    break;
                }
            }
            let hyperlink = row.hyperlinks.get(run_index).and_then(|run| {
                (col >= run.start_column && col < run.start_column.saturating_add(run.length))
                    .then(|| hyperlink_map.get(&run.hyperlink_id).copied())
                    .flatten()
            });
            let width = usize::from(cell.spacer_remaining.is_none());
            row_cells.push(HintCell {
                col,
                width,
                text: cell.content.as_str(),
                hyperlink,
            });
        }
        wrapped_flags.push(previous_wrapped);
        previous_wrapped = !row.linebreak && row.cells.iter().any(|cell| !cell.content.is_empty());
        per_row_cells.push(row_cells);
    }

    let hint_rows: Vec<HintRow<'_>> = per_row_cells
        .iter()
        .enumerate()
        .map(|(row, cells)| HintRow {
            row,
            cells: cells.as_slice(),
            wrapped_from_previous: wrapped_flags[row],
        })
        .collect();

    scan_visible_rows(&hint_rows, config)
}

#[cfg(test)]
mod tests {
    use splinterm_core::SplintId;
    use splinterm_protocol::{
        ActiveScreen, CellAttributes, ColorSource, TerminalCell, TerminalHyperlink,
        TerminalHyperlinkRun, TerminalInputModes, TerminalRow, UnderlineStyle,
    };

    use super::*;

    fn plain_cell(ch: &str) -> TerminalCell {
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

    fn snapshot_with_lines(lines: &[&str], hyperlinks: Vec<TerminalHyperlink>) -> TerminalSnapshot {
        let columns = 60;
        let visible_rows = lines
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                let mut cells = vec![plain_cell(""); columns];
                for (col, ch) in line.chars().take(columns).enumerate() {
                    cells[col] = plain_cell(&ch.to_string());
                }
                TerminalRow {
                    row_id: Some(u64::try_from(idx + 1).unwrap()),
                    linebreak: true,
                    cells,
                    prompt_mark: None,
                    hyperlinks: Vec::new(),
                }
            })
            .collect::<Vec<_>>();
        TerminalSnapshot {
            splint_id: SplintId::new(),
            incarnation: 1,
            revision: 1,
            columns,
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
            oldest_available_scrollback_row_id: None,
            newest_available_scrollback_row_id: None,
            available_scrollback_rows: 0,
            omitted_oldest_scrollback_rows: 0,
            scrollback_rows: Vec::new(),
            images: None,
            prompt_state: None,
            cwd: None,
            progress: None,
            hyperlinks,
            exited_code: None,
            exited_signal: None,
        }
    }

    #[test]
    fn quick_select_scans_urls_and_osc8_and_routes_copy_paste_open() {
        let mut snap = snapshot_with_lines(
            &["visit https://example.com/docs and click here"],
            vec![TerminalHyperlink {
                hyperlink_id: 1,
                id: None,
                uri: "https://splinterm.dev".to_owned(),
            }],
        );
        snap.visible_rows[0].hyperlinks.push(TerminalHyperlinkRun {
            start_column: 35,
            length: 10,
            hyperlink_id: 1,
        });

        let mut state = QuickSelectState::scan(&snap, &HintScannerConfig::default())
            .expect("should detect hints");
        assert!(state.hints.len() >= 2);
        let first_label = state.hints[0].label.clone();
        let first_text = state.hints[0].text.clone();
        let first_char = first_label.chars().next().unwrap();

        // Plain label copies.
        assert_eq!(
            state.push_char(first_char, false, false),
            QuickSelectOutcome::Copy(first_text.clone())
        );

        // Shift+label pastes.
        let mut state2 = QuickSelectState::scan(&snap, &HintScannerConfig::default()).unwrap();
        assert_eq!(
            state2.push_char(first_char, true, false),
            QuickSelectOutcome::Paste(first_text.clone())
        );

        // Ctrl+label opens allowlisted URL.
        let mut state3 = QuickSelectState::scan(&snap, &HintScannerConfig::default()).unwrap();
        assert_eq!(
            state3.push_char(first_char, false, true),
            QuickSelectOutcome::OpenUrl(first_text)
        );
    }

    #[test]
    fn quick_select_rejects_disallowed_osc8_schemes_from_url_open() {
        let mut snap = snapshot_with_lines(
            &["danger link"],
            vec![TerminalHyperlink {
                hyperlink_id: 1,
                id: None,
                uri: "file:///etc/passwd".to_owned(),
            }],
        );
        snap.visible_rows[0].hyperlinks.push(TerminalHyperlinkRun {
            start_column: 0,
            length: 11,
            hyperlink_id: 1,
        });
        assert!(QuickSelectState::scan(&snap, &HintScannerConfig::default()).is_none());
    }
}
