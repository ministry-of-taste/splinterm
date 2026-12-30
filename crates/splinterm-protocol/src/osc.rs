//! Additive wire DTOs for modern OSC terminal metadata:
//! - OSC 133 semantic prompts (per-row marks, terminal zone state, prompt-jump
//!   and command-output span helpers)
//! - OSC 7 untrusted working-directory hints
//! - OSC 8 bounded explicit hyperlinks
//! - OSC 9;4 progress indicators
//! - OSC 9/99/777 bounded, sanitized, display-only notifications
//!
//! Every value decoded here originates from untrusted terminal output and is
//! strictly length-bounded and validated before acceptance.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{ErrorCode, MAX_ROWS, MAX_SCROLLBACK_LINES, ProtocolError, TerminalRow, bool_is_false};

/// Maximum UTF-8 byte length of an OSC 7 working-directory path.
pub const MAX_OSC7_CWD_BYTES: usize = 4_096;
/// Maximum UTF-8 byte length of an OSC 7 hostname component.
pub const MAX_OSC7_HOST_BYTES: usize = 255;

/// Maximum interned OSC 8 hyperlink entries carried in one snapshot, update,
/// or scrollback page.
pub const MAX_HYPERLINKS_PER_SNAPSHOT: usize = 1_024;
/// Maximum UTF-8 byte length of one OSC 8 URI.
pub const MAX_HYPERLINK_URI_BYTES: usize = 2_048;
/// Maximum UTF-8 byte length of one optional OSC 8 `id=` parameter.
pub const MAX_HYPERLINK_ID_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a sanitized display-only notification title.
pub const MAX_TERMINAL_NOTIFICATION_TITLE_BYTES: usize = 256;
/// Maximum UTF-8 byte length of a sanitized display-only notification body.
pub const MAX_TERMINAL_NOTIFICATION_BODY_BYTES: usize = 1_024;

#[must_use]
pub(crate) fn is_disallowed_osc_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// Active OSC 133 semantic zone on the normal screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticPromptZone {
    #[default]
    None,
    Prompt,
    Input,
    Output,
}

/// Per-row OSC 133 semantic prompt metadata carried additively on [`TerminalRow`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent OSC 133 lifecycle markers can coincide on one terminal row"
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticPromptMark {
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub prompt_start: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub command_start: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub output_start: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub command_finished: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub finished_after_output: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub finished_without_output: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    pub output_row: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl SemanticPromptMark {
    /// Returns whether no semantic prompt mark or exit status is set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.prompt_start
            && !self.command_start
            && !self.output_start
            && !self.command_finished
            && !self.finished_after_output
            && !self.finished_without_output
            && !self.output_row
            && self.exit_code.is_none()
    }

    /// Validates internal mark invariants.
    ///
    /// # Errors
    /// Returns `InvalidArgument` when dependent finish flags or `exit_code`
    /// contradict `command_finished` / `output_start`.
    pub fn validate(self) -> Result<(), ProtocolError> {
        let valid = (!self.finished_after_output || (self.output_start && self.command_finished))
            && (!self.finished_without_output
                || (self.command_finished && !self.finished_after_output))
            && (self.exit_code.is_none() || self.command_finished);
        if !valid {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "semantic prompt mark flags are inconsistent",
            ));
        }
        Ok(())
    }
}

/// Terminal-level OSC 133 shell integration state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticPromptState {
    pub zone: SemanticPromptZone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i32>,
}

impl SemanticPromptState {
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self.zone, SemanticPromptZone::None) && self.last_exit_code.is_none()
    }
}

/// One live OSC 133 semantic prompt transition delivered on a subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SemanticPromptEvent {
    PromptStart,
    CommandStart,
    OutputStart,
    CommandFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
}

/// Direction for semantic prompt navigation (`OSC 133;A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptJumpDirection {
    Previous,
    Next,
}

/// Bounded row-ID span covering one command's retained normal-screen output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandOutputSpan {
    pub start_row_id: u64,
    pub end_row_id: u64,
    pub row_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub finished: bool,
    pub truncated: bool,
}

impl CommandOutputSpan {
    /// Validates bounds. Row IDs identify chronological endpoints and need not increase.
    ///
    /// # Errors
    /// Returns `InvalidArgument` when row IDs are zero or disagree with the length or `row_count`
    /// is zero or exceeds the maximum retained history + visible rows.
    pub fn validate(self) -> Result<(), ProtocolError> {
        let max_rows = MAX_SCROLLBACK_LINES + usize::from(MAX_ROWS);
        if self.start_row_id == 0
            || self.end_row_id == 0
            || (self.start_row_id == self.end_row_id) != (self.row_count == 1)
            || self.row_count == 0
            || self.row_count > max_rows
        {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "command output span is invalid",
            ));
        }
        Ok(())
    }
}

/// Returns row IDs in display order for every row marked with `OSC 133;A` (`prompt_start`).
#[must_use]
pub fn prompt_row_ids(rows: &[TerminalRow]) -> Vec<u64> {
    rows.iter()
        .filter_map(|row| {
            let row_id = row.row_id?;
            row.prompt_mark
                .filter(|mark| mark.prompt_start)
                .map(|_| row_id)
        })
        .collect()
}

/// Finds the nearest retained `OSC 133;A` prompt row strictly before `from_row_id`.
#[must_use]
pub fn previous_prompt_row(rows: &[TerminalRow], from_row_id: u64) -> Option<u64> {
    let index = rows
        .iter()
        .position(|row| row.row_id == Some(from_row_id))?;
    rows[..index].iter().rev().find_map(prompt_id)
}

/// Finds the nearest retained `OSC 133;A` prompt row strictly after `from_row_id`.
#[must_use]
pub fn next_prompt_row(rows: &[TerminalRow], from_row_id: u64) -> Option<u64> {
    let index = rows
        .iter()
        .position(|row| row.row_id == Some(from_row_id))?;
    rows[index + 1..].iter().find_map(prompt_id)
}

fn prompt_id(row: &TerminalRow) -> Option<u64> {
    row.prompt_mark.filter(|mark| mark.prompt_start)?;
    row.row_id
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputStartSearch {
    Found(usize),
    BoundaryWithoutOutputStart,
    ScrolledOff,
}

fn is_output_row(row: &TerminalRow) -> bool {
    row.prompt_mark
        .is_some_and(|mark| mark.output_row || mark.finished_after_output)
}

fn resolve_output_start_index(rows: &[TerminalRow], output_start_index: usize) -> Option<usize> {
    if is_output_row(&rows[output_start_index]) {
        Some(output_start_index)
    } else {
        output_start_index.checked_add(1)
    }
}

fn find_output_start_before(
    rows: &[TerminalRow],
    end_index: usize,
    end_is_finish_row: bool,
) -> OutputStartSearch {
    for index in (0..=end_index).rev() {
        let mark = rows[index].prompt_mark.unwrap_or_default();
        if mark.output_start {
            return OutputStartSearch::Found(index);
        }
        if mark.prompt_start
            || mark.command_start
            || (mark.command_finished && !(end_is_finish_row && index == end_index))
        {
            return OutputStartSearch::BoundaryWithoutOutputStart;
        }
    }
    OutputStartSearch::ScrolledOff
}

/// Locates the most recent command output span present in an ordered slice of
/// retained rows (scrollback followed by visible rows).
#[must_use]
pub fn last_command_output_span(rows: &[TerminalRow]) -> Option<CommandOutputSpan> {
    if rows.is_empty() {
        return None;
    }

    // Prefer the most recent completed command (`OSC 133;D`), falling back to
    // an in-progress command (`OSC 133;C`).
    if let Some((finish_index, finish_mark)) =
        rows.iter().enumerate().rev().find_map(|(index, row)| {
            let mark = row.prompt_mark?;
            mark.command_finished.then_some((index, mark))
        })
    {
        if finish_mark.finished_without_output {
            return None;
        }
        let end_is_finish_row = finish_mark.finished_after_output || finish_mark.output_row;
        let end_index = if end_is_finish_row {
            finish_index
        } else {
            finish_index.checked_sub(1)?
        };
        let (start_index, truncated) =
            match find_output_start_before(rows, end_index, end_is_finish_row) {
                OutputStartSearch::Found(index) => {
                    (resolve_output_start_index(rows, index)?, false)
                }
                OutputStartSearch::BoundaryWithoutOutputStart => return None,
                OutputStartSearch::ScrolledOff => (0, true),
            };
        if start_index > end_index || !rows[start_index..=end_index].iter().any(is_output_row) {
            return None;
        }
        let start_row_id = rows[start_index].row_id?;
        let end_row_id = rows[end_index].row_id?;
        return Some(CommandOutputSpan {
            start_row_id,
            end_row_id,
            row_count: end_index - start_index + 1,
            exit_code: finish_mark.exit_code,
            finished: true,
            truncated,
        });
    }

    let output_start_index = rows.iter().enumerate().rev().find_map(|(index, row)| {
        row.prompt_mark
            .is_some_and(|mark| mark.output_start)
            .then_some(index)
    })?;
    let start_index = resolve_output_start_index(rows, output_start_index)?;
    if start_index >= rows.len() {
        return None;
    }
    let end_index = rows[start_index..]
        .iter()
        .rposition(is_output_row)
        .map(|offset| start_index + offset)?;
    let start_row_id = rows[start_index].row_id?;
    let end_row_id = rows[end_index].row_id?;
    Some(CommandOutputSpan {
        start_row_id,
        end_row_id,
        row_count: end_index - start_index + 1,
        exit_code: None,
        finished: false,
        truncated: false,
    })
}

/// Locates the command output span belonging to the `OSC 133;A` prompt on
/// `prompt_row_id` within an ordered slice of retained rows.
#[must_use]
pub fn command_output_span_for_prompt(
    rows: &[TerminalRow],
    prompt_row_id: u64,
) -> Option<CommandOutputSpan> {
    let prompt_index = rows.iter().position(|row| {
        row.row_id == Some(prompt_row_id) && row.prompt_mark.is_some_and(|mark| mark.prompt_start)
    })?;
    let next_prompt = rows[prompt_index + 1..]
        .iter()
        .position(|row| row.prompt_mark.is_some_and(|mark| mark.prompt_start))
        .map_or(rows.len(), |offset| prompt_index + 1 + offset);
    let window = &rows[prompt_index..next_prompt];
    let start_offset = window
        .iter()
        .position(|row| row.prompt_mark.is_some_and(|mark| mark.output_start))?;
    let start_index = resolve_output_start_index(rows, prompt_index + start_offset)?;
    let finish = window[start_offset..]
        .iter()
        .enumerate()
        .find_map(|(offset, row)| {
            let mark = row.prompt_mark?;
            (mark.command_finished && (offset > 0 || mark.finished_after_output))
                .then_some((start_offset + offset, mark))
        });
    let (end_index, exit_code, finished) = match finish {
        Some((finish_offset, finish_mark)) => {
            if finish_mark.finished_without_output {
                return None;
            }
            let end_offset = if finish_mark.finished_after_output || finish_mark.output_row {
                finish_offset
            } else {
                finish_offset.checked_sub(1)?
            };
            (prompt_index + end_offset, finish_mark.exit_code, true)
        }
        None => {
            if let Some(boundary_mark) = rows
                .get(next_prompt)
                .and_then(|row| row.prompt_mark)
                .filter(|mark| mark.command_finished && !mark.finished_after_output)
            {
                if boundary_mark.finished_without_output {
                    return None;
                }
                let end = if boundary_mark.output_row {
                    next_prompt
                } else {
                    next_prompt.checked_sub(1)?
                };
                (end, boundary_mark.exit_code, true)
            } else {
                let window_end = prompt_index + window.len() - 1;
                if start_index > window_end {
                    return None;
                }
                let end = rows[start_index..=window_end]
                    .iter()
                    .rposition(is_output_row)
                    .map(|offset| start_index + offset)?;
                (end, None, false)
            }
        }
    };
    if start_index > end_index || !rows[start_index..=end_index].iter().any(is_output_row) {
        return None;
    }
    let start_row_id = rows[start_index].row_id?;
    let end_row_id = rows[end_index].row_id?;
    Some(CommandOutputSpan {
        start_row_id,
        end_row_id,
        row_count: end_index - start_index + 1,
        exit_code,
        finished,
        truncated: false,
    })
}

/// Untrusted working-directory hint reported by OSC 7 (`file://host/path`).
///
/// Terminal output is untrusted: callers treat this as display/hint metadata
/// and enforce host/filesystem validation before using it as a path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalWorkingDirectory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub path: String,
}

impl TerminalWorkingDirectory {
    /// Validates bounded path and optional host without touching the filesystem.
    ///
    /// # Errors
    /// Returns `InvalidArgument` when the path is empty, non-absolute,
    /// oversized, or contains disallowed control/bidi characters, or when the
    /// host is empty, oversized, or contains whitespace, slashes, or controls.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        let host_ok = self.host.as_deref().is_none_or(|host| {
            !host.is_empty()
                && host.len() <= MAX_OSC7_HOST_BYTES
                && !host.chars().any(|ch| {
                    is_disallowed_osc_control(ch) || ch.is_whitespace() || ch == '/' || ch == '\\'
                })
        });
        let path_ok = !self.path.is_empty()
            && self.path.len() <= MAX_OSC7_CWD_BYTES
            && self.path.starts_with('/')
            && !self.path.chars().any(is_disallowed_osc_control);
        if !(host_ok && path_ok) {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "terminal working directory hint is invalid",
            ));
        }
        Ok(())
    }
}

/// One bounded, untrusted OSC 8 hyperlink entry carried in a snapshot, update,
/// or scrollback page.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalHyperlink {
    /// Nonzero identifier referenced by [`TerminalHyperlinkRun::hyperlink_id`].
    pub hyperlink_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub uri: String,
}

impl crate::TerminalSnapshot {
    /// Reconciles page or live OSC 8 metadata with the rows retained locally.
    /// Keep the visible and held screens first when the table reaches its cap.
    /// Never reinterpret an existing label using a different destination.
    pub fn merge_retained_hyperlinks(
        &mut self,
        incoming: impl IntoIterator<Item = TerminalHyperlink>,
        held: Option<&[TerminalRow]>,
    ) {
        let mut table = std::collections::BTreeMap::new();
        for link in std::mem::take(&mut self.hyperlinks)
            .into_iter()
            .chain(incoming)
        {
            if link.validate().is_err() {
                continue;
            }
            table
                .entry(link.hyperlink_id)
                .and_modify(|entry: &mut Option<TerminalHyperlink>| {
                    if entry.as_ref() != Some(&link) {
                        *entry = None;
                    }
                })
                .or_insert(Some(link));
        }
        if table.is_empty() {
            return;
        }
        let mut retained = std::collections::BTreeMap::new();
        for run in self
            .visible_rows
            .iter()
            .chain(held.unwrap_or_default())
            .chain(&self.scrollback_rows)
            .flat_map(|row| &row.hyperlinks)
        {
            if retained.len() == MAX_HYPERLINKS_PER_SNAPSHOT {
                break;
            }
            if let Some(Some(link)) = table.remove(&run.hyperlink_id) {
                retained.insert(run.hyperlink_id, link);
            }
        }
        for row in self
            .visible_rows
            .iter_mut()
            .chain(&mut self.scrollback_rows)
        {
            row.hyperlinks
                .retain(|run| retained.contains_key(&run.hyperlink_id));
        }
        self.hyperlinks = retained.into_values().collect();
    }
}

impl TerminalHyperlink {
    /// Validates nonzero ID, byte limits, and control-character exclusion.
    ///
    /// # Errors
    /// Returns `InvalidArgument` for malformed or oversized hyperlink metadata.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        let uri_ok = !self.uri.is_empty()
            && self.uri.len() <= MAX_HYPERLINK_URI_BYTES
            && !self.uri.trim().is_empty()
            && !self.uri.chars().any(is_disallowed_osc_control);
        let id_ok = self.id.as_deref().is_none_or(|id| {
            !id.is_empty()
                && id.len() <= MAX_HYPERLINK_ID_BYTES
                && !id.chars().any(is_disallowed_osc_control)
        });
        if self.hyperlink_id == 0 || !uri_ok || !id_ok {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "terminal hyperlink metadata is invalid",
            ));
        }
        Ok(())
    }
}

/// Run-length encoded OSC 8 hyperlink span attached to a [`TerminalRow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalHyperlinkRun {
    pub start_column: usize,
    pub length: usize,
    pub hyperlink_id: u32,
}

/// Validates a bounded, unique-ID OSC 8 hyperlink table.
///
/// # Errors
/// Returns `ResourceLimit` when `entries.len() > MAX_HYPERLINKS_PER_SNAPSHOT`,
/// or `InvalidArgument` for invalid or duplicate entries.
pub fn validate_hyperlink_table(
    entries: &[TerminalHyperlink],
) -> Result<BTreeSet<u32>, ProtocolError> {
    if entries.len() > MAX_HYPERLINKS_PER_SNAPSHOT {
        return Err(ProtocolError::new(
            ErrorCode::ResourceLimit,
            "terminal hyperlink table exceeds limit",
        ));
    }
    let mut ids = BTreeSet::new();
    for entry in entries {
        entry.validate()?;
        if !ids.insert(entry.hyperlink_id) {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "terminal hyperlink table contains duplicate identifier",
            ));
        }
    }
    Ok(ids)
}

/// Validates a row's optional OSC 133 prompt mark and OSC 8 hyperlink runs.
///
/// When `known_ids` is `Some`, every hyperlink run must reference an entry
/// present in that table.
///
/// # Errors
/// Returns `InvalidArgument` for inconsistent marks or malformed/overlapping
/// hyperlink runs.
pub fn validate_row_osc_metadata(
    row: &TerminalRow,
    max_columns: usize,
    known_ids: Option<&BTreeSet<u32>>,
) -> Result<(), ProtocolError> {
    if let Some(mark) = row.prompt_mark {
        mark.validate()?;
    }
    let mut previous_end = 0_usize;
    for run in &row.hyperlinks {
        let Some(end) = run.start_column.checked_add(run.length) else {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "terminal hyperlink run overflows column bounds",
            ));
        };
        if run.hyperlink_id == 0
            || run.length == 0
            || run.start_column < previous_end
            || end > max_columns
            || known_ids.is_some_and(|ids| !ids.contains(&run.hyperlink_id))
        {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "terminal hyperlink run is invalid or out of bounds",
            ));
        }
        previous_end = end;
    }
    Ok(())
}

/// Progress indicator state reported by OSC 9;4.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalProgressState {
    #[default]
    Hidden,
    Normal,
    Error,
    Indeterminate,
    Paused,
}

/// Bounded OSC 9;4 progress indicator payload.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalProgress {
    pub state: TerminalProgressState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
}

impl TerminalProgress {
    #[must_use]
    pub const fn is_hidden(self) -> bool {
        matches!(self.state, TerminalProgressState::Hidden) && self.progress.is_none()
    }

    /// Validates that `progress` matches `state` and stays in `0..=100`.
    ///
    /// # Errors
    /// Returns `InvalidArgument` for percentages above 100 or a percentage
    /// attached to `Hidden` / `Indeterminate`.
    pub fn validate(self) -> Result<(), ProtocolError> {
        let valid = match self.state {
            TerminalProgressState::Hidden | TerminalProgressState::Indeterminate => {
                self.progress.is_none()
            }
            TerminalProgressState::Normal
            | TerminalProgressState::Error
            | TerminalProgressState::Paused => self.progress.is_none_or(|value| value <= 100),
        };
        if !valid {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "terminal progress state is invalid",
            ));
        }
        Ok(())
    }
}

/// Bounded, sanitized, display-only desktop notification from OSC 9, 99, or 777.
///
/// Display data only; never carries authority or action callbacks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalNotification {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

impl TerminalNotification {
    /// Validates bounded UTF-8 byte lengths and control/bidi exclusion.
    ///
    /// # Errors
    /// Returns `InvalidArgument` for empty, oversized, or unsanitized text.
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if (self.title.is_empty() && self.body.is_empty())
            || self.title.len() > MAX_TERMINAL_NOTIFICATION_TITLE_BYTES
            || self.body.len() > MAX_TERMINAL_NOTIFICATION_BODY_BYTES
            || self.title.chars().any(is_disallowed_osc_control)
            || self.body.chars().any(is_disallowed_osc_control)
        {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "terminal notification is empty, oversized, or contains disallowed controls",
            ));
        }
        Ok(())
    }
}

fn sanitize_notification_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for ch in raw.chars() {
        let mapped = if matches!(ch, '\t' | '\n' | '\r') {
            ' '
        } else if is_disallowed_osc_control(ch) {
            continue;
        } else {
            ch
        };
        if out.len().saturating_add(mapped.len_utf8()) > max_bytes {
            break;
        }
        out.push(mapped);
    }
    let trimmed = out.trim();
    if trimmed.len() == out.len() {
        out
    } else {
        trimmed.to_owned()
    }
}

/// Sanitizes untrusted title and body strings into a bounded display-only
/// [`TerminalNotification`], or `None` when nothing displayable remains.
#[must_use]
pub fn sanitize_terminal_notification(title: &str, body: &str) -> Option<TerminalNotification> {
    let title = sanitize_notification_text(title, MAX_TERMINAL_NOTIFICATION_TITLE_BYTES);
    let body = sanitize_notification_text(body, MAX_TERMINAL_NOTIFICATION_BODY_BYTES);
    if title.is_empty() && body.is_empty() {
        return None;
    }
    Some(TerminalNotification { title, body })
}
