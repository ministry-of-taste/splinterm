//! Modern OSC terminal metadata: semantic prompts (OSC 133), CWD hints (OSC 7),
//! progress reporting (OSC 9;4), and display-only notifications (OSC 9/99/777).
//!
//! Every payload parsed here originates from untrusted terminal output and is
//! strictly length-bounded and sanitized or rejected on control characters.

use std::{fmt, marker::PhantomData};

use base64::{
    Engine as _,
    alphabet::STANDARD,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{SeqAccess, Visitor},
};

use crate::hyperlink::is_disallowed_control;

/// Maximum UTF-8 byte length accepted for an OSC 7 URI payload.
pub const OSC7_MAX_BYTES: usize = 4_096;

/// Maximum UTF-8 byte length accepted for an OSC 7 hostname component.
pub const OSC7_MAX_HOST_BYTES: usize = 255;

/// Maximum UTF-8 byte length of a sanitized notification title.
pub const NOTIFICATION_MAX_TITLE_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a sanitized notification body.
pub const NOTIFICATION_MAX_BODY_BYTES: usize = 1_024;

/// Maximum number of concurrent in-flight multi-part OSC 99 notifications.
const OSC99_MAX_PENDING: usize = 4;

/// Maximum UTF-8 byte length of an OSC 99 correlation `id` (`i=...`).
const OSC99_MAX_ID_BYTES: usize = 64;

/// Maximum encoded base64 payload bytes accepted for one OSC 99 chunk.
const OSC99_MAX_BASE64_BYTES: usize = NOTIFICATION_MAX_BODY_BYTES.div_ceil(3) * 4;

/// Active semantic zone tracked by OSC 133 shell integration.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticPromptZone {
    /// Outside any active prompt/command zone.
    #[default]
    None,
    /// Inside prompt text (`133;A` .. `133;B`).
    Prompt,
    /// Inside user command input (`133;B` .. `133;C`).
    Input,
    /// Inside command execution output (`133;C` .. `133;D`).
    Output,
}

/// Per-row OSC 133 semantic prompt metadata retained across scrollback, reflow,
/// snapshots, and checkpoints.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent OSC 133 lifecycle markers can coincide on one terminal row"
)]
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticPromptMark {
    /// Row received `OSC 133;A` (prompt start).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt_start: bool,
    /// Row received `OSC 133;B` (command input start).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub command_start: bool,
    /// Row received `OSC 133;C` (command output start).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_start: bool,
    /// Row received `OSC 133;D` (command finished).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub command_finished: bool,
    /// `OSC 133;D` arrived on this row after `OSC 133;C` on the same row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finished_after_output: bool,
    /// `OSC 133;D` arrived on this row after `133;A`/`133;B` without `133;C`
    /// (e.g. an aborted/interrupted prompt line).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finished_without_output: bool,
    /// At least one glyph was printed on this row during the `Output` zone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub output_row: bool,
    /// Exit status reported by `OSC 133;D;<exit_code>` on this row, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl SemanticPromptMark {
    /// Returns whether no semantic prompt mark or exit status is recorded.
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

    /// Combines another row's marks into this one (e.g., when reflow merges
    /// soft-wrapped rows back onto one line).
    pub(crate) fn merge(&mut self, other: Self) {
        if self.output_start && other.command_finished {
            self.finished_after_output = true;
            self.finished_without_output = false;
        } else if (self.prompt_start || self.command_start)
            && !self.output_start
            && other.command_finished
            && !other.output_start
        {
            self.finished_without_output = true;
        }
        self.prompt_start |= other.prompt_start;
        self.command_start |= other.command_start;
        self.output_start |= other.output_start;
        self.command_finished |= other.command_finished;
        self.finished_after_output |= other.finished_after_output;
        if other.finished_without_output && !self.finished_after_output {
            self.finished_without_output = true;
        }
        self.output_row |= other.output_row;
        if other.exit_code.is_some() {
            self.exit_code = other.exit_code;
        }
    }

    pub(crate) const fn checkpoint_is_valid(self) -> bool {
        !self.is_empty()
            && (!self.finished_after_output || (self.output_start && self.command_finished))
            && (!self.finished_without_output
                || (self.command_finished && !self.finished_after_output))
            && (self.exit_code.is_none() || self.command_finished)
    }
}

/// Terminal-level OSC 133 shell integration state.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticPromptState {
    /// Currently active semantic zone on the normal screen.
    pub zone: SemanticPromptZone,
    /// Most recently reported `133;D;<exit_code>` exit code, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i32>,
}

impl SemanticPromptState {
    #[must_use]
    pub const fn is_default(&self) -> bool {
        matches!(self.zone, SemanticPromptZone::None) && self.last_exit_code.is_none()
    }
}

/// Semantic prompt lifecycle transition emitted by OSC 133.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SemanticPromptEvent {
    /// `OSC 133;A`: prompt start.
    PromptStart,
    /// `OSC 133;B`: command input start.
    CommandStart,
    /// `OSC 133;C`: command output start.
    OutputStart,
    /// `OSC 133;D[;exit_code]`: command finished.
    CommandFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
}

/// Retained normal-screen row span containing one command's output.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CommandOutputSpan {
    /// Oldest retained row ID belonging to the command output.
    pub start_row_id: u64,
    /// Newest retained row ID belonging to the command output (inclusive).
    pub end_row_id: u64,
    /// Number of retained rows in the span (at least 1).
    pub row_count: usize,
    /// Exit code reported by `OSC 133;D`, if available.
    pub exit_code: Option<i32>,
    /// Whether `OSC 133;D` has finished this command.
    pub finished: bool,
    /// Whether the `OSC 133;C` start row had already scrolled out of history.
    pub truncated: bool,
}

/// Parses the payload after `133;`.
#[must_use]
pub(crate) fn parse_osc133(data: &str) -> Option<SemanticPromptEvent> {
    let mut parts = data.split(';');
    match parts.next()? {
        "A" => Some(SemanticPromptEvent::PromptStart),
        "B" => Some(SemanticPromptEvent::CommandStart),
        "C" => Some(SemanticPromptEvent::OutputStart),
        "D" => {
            let exit_code = parts.next().and_then(|raw| {
                if raw.is_empty() || raw.contains('=') {
                    None
                } else {
                    raw.parse::<i32>().ok()
                }
            });
            Some(SemanticPromptEvent::CommandFinished { exit_code })
        }
        _ => None,
    }
}

/// Untrusted working-directory hint reported by OSC 7 (`file://host/path`).
///
/// Terminal output is untrusted. Callers must treat this strictly as a
/// display/hint value and enforce host/filesystem policy before acting on it.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkingDirectory {
    /// Optional hostname component (absent for `file:///path`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Percent-decoded absolute path beginning with `/`.
    pub path: String,
}

impl WorkingDirectory {
    #[must_use]
    pub(crate) fn is_valid(&self) -> bool {
        let host_ok = self.host.as_deref().is_none_or(|host| {
            !host.is_empty()
                && host.len() <= OSC7_MAX_HOST_BYTES
                && !host.chars().any(|ch| {
                    is_disallowed_control(ch) || ch.is_whitespace() || ch == '/' || ch == '\\'
                })
        });
        let path_ok = !self.path.is_empty()
            && self.path.len() <= OSC7_MAX_BYTES
            && self.path.starts_with('/')
            && !self.path.chars().any(is_disallowed_control);
        host_ok && path_ok
    }
}

/// Parses an OSC 7 payload (`file://host/path`) with strict byte limits,
/// percent-decoding, UTF-8 validation, and control-character rejection.
#[must_use]
pub(crate) fn parse_osc7(data: &str) -> Option<WorkingDirectory> {
    if data.is_empty() || data.len() > OSC7_MAX_BYTES {
        return None;
    }
    let prefix = data.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &data[7..];
    let (raw_host, raw_after_slash) = rest.split_once('/')?;

    let host = if raw_host.is_empty() {
        None
    } else {
        let decoded_host = percent_decode_utf8(raw_host, OSC7_MAX_HOST_BYTES)?;
        if decoded_host.is_empty()
            || decoded_host.chars().any(|ch| {
                is_disallowed_control(ch) || ch.is_whitespace() || ch == '/' || ch == '\\'
            })
        {
            return None;
        }
        Some(decoded_host)
    };

    let mut path_bytes =
        Vec::with_capacity(raw_after_slash.len().saturating_add(1).min(OSC7_MAX_BYTES));
    path_bytes.push(b'/');
    percent_decode_into(raw_after_slash, OSC7_MAX_BYTES, &mut path_bytes)?;
    let path = String::from_utf8(path_bytes).ok()?;
    if path.chars().any(is_disallowed_control) {
        return None;
    }

    let cwd = WorkingDirectory { host, path };
    cwd.is_valid().then_some(cwd)
}

fn percent_decode_utf8(input: &str, max_bytes: usize) -> Option<String> {
    let mut bytes = Vec::with_capacity(input.len().min(max_bytes));
    percent_decode_into(input, max_bytes, &mut bytes)?;
    String::from_utf8(bytes).ok()
}

fn percent_decode_into(input: &str, max_bytes: usize, out: &mut Vec<u8>) -> Option<()> {
    let raw = input.as_bytes();
    let mut index = 0;
    while index < raw.len() {
        let byte = if raw[index] == b'%' {
            let hi = hex_nibble(*raw.get(index + 1)?)?;
            let lo = hex_nibble(*raw.get(index + 2)?)?;
            index += 3;
            (hi << 4) | lo
        } else {
            let byte = raw[index];
            index += 1;
            byte
        };
        if out.len() >= max_bytes {
            return None;
        }
        out.push(byte);
    }
    Some(())
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Progress indicator state reported by OSC 9;4.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    /// Progress bar hidden / cleared (`9;4;0`).
    #[default]
    Hidden,
    /// Normal determinate progress (`9;4;1`).
    Normal,
    /// Error progress (`9;4;2`).
    Error,
    /// Indeterminate / pulsing progress (`9;4;3`).
    Indeterminate,
    /// Paused progress (`9;4;4`).
    Paused,
}

/// Bounded OSC 9;4 progress report.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProgressReport {
    /// Active progress state.
    pub state: ProgressState,
    /// Optional percentage clamped to `0..=100`. Always `None` for
    /// [`ProgressState::Hidden`] and [`ProgressState::Indeterminate`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
}

impl ProgressReport {
    #[must_use]
    pub const fn is_hidden(&self) -> bool {
        matches!(self.state, ProgressState::Hidden) && self.progress.is_none()
    }

    #[must_use]
    pub(crate) const fn is_valid(self) -> bool {
        match self.state {
            ProgressState::Hidden | ProgressState::Indeterminate => self.progress.is_none(),
            ProgressState::Normal | ProgressState::Error | ProgressState::Paused => {
                match self.progress {
                    Some(value) => value <= 100,
                    None => true,
                }
            }
        }
    }
}

/// Parses an OSC 9;4 payload (`<state>[;<progress>]` after `9;4;`).
#[must_use]
pub(crate) fn parse_osc9_progress(
    params: &str,
    previous_progress: Option<u8>,
) -> Option<ProgressReport> {
    let mut parts = params.split(';');
    let state_raw = parts.next()?;
    let progress_raw = parts.next().filter(|value| !value.is_empty());
    let parsed_progress = match progress_raw {
        Some(raw) => Some(parse_clamped_percent(raw)?),
        None => None,
    };
    let report = match state_raw {
        "0" => ProgressReport {
            state: ProgressState::Hidden,
            progress: None,
        },
        "1" => ProgressReport {
            state: ProgressState::Normal,
            progress: Some(parsed_progress.unwrap_or(0)),
        },
        "2" => ProgressReport {
            state: ProgressState::Error,
            progress: parsed_progress.or(previous_progress),
        },
        "3" => ProgressReport {
            state: ProgressState::Indeterminate,
            progress: None,
        },
        "4" => ProgressReport {
            state: ProgressState::Paused,
            progress: parsed_progress.or(previous_progress),
        },
        _ => return None,
    };
    Some(report)
}

fn parse_clamped_percent(raw: &str) -> Option<u8> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut value: u8 = 0;
    for byte in raw.bytes() {
        value = value.saturating_mul(10).saturating_add(byte - b'0');
        if value >= 100 {
            return Some(100);
        }
    }
    Some(value)
}

/// Bounded, sanitized, display-only desktop notification from OSC 9, 99, or 777.
///
/// All text originates from untrusted terminal output: control characters and
/// bidirectional overrides are stripped, and byte lengths are strictly capped.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalNotification {
    /// Sanitized notification title (at most [`NOTIFICATION_MAX_TITLE_BYTES`]).
    pub title: String,
    /// Sanitized notification body (at most [`NOTIFICATION_MAX_BODY_BYTES`]).
    pub body: String,
}

impl TerminalNotification {
    #[must_use]
    pub(crate) fn is_valid(&self) -> bool {
        (!self.title.is_empty() || !self.body.is_empty())
            && self.title.len() <= NOTIFICATION_MAX_TITLE_BYTES
            && self.body.len() <= NOTIFICATION_MAX_BODY_BYTES
            && !self.title.chars().any(is_disallowed_control)
            && !self.body.chars().any(is_disallowed_control)
    }
}

/// Sanitizes untrusted display text for notifications: converts whitespace
/// controls (`\t`, `\r`, `\n`) to single spaces, strips all other control
/// characters and bidirectional overrides, trims outer whitespace, and caps at
/// `max_bytes` on a valid UTF-8 character boundary.
#[must_use]
pub(crate) fn sanitize_display_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    for ch in raw.chars() {
        let mapped = if matches!(ch, '\t' | '\n' | '\r') {
            ' '
        } else if is_disallowed_control(ch) {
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

/// Parses a display-only OSC 9 notification (`data` after `9;`, excluding `4`/`4;...`).
#[must_use]
pub(crate) fn parse_osc9_notification(data: &str) -> Option<TerminalNotification> {
    let body = sanitize_display_text(data, NOTIFICATION_MAX_BODY_BYTES);
    if body.is_empty() {
        return None;
    }
    Some(TerminalNotification {
        title: String::new(),
        body,
    })
}

/// Parses a display-only OSC 777 notification (`notify;<title>;<body>` after `777;`).
#[must_use]
pub(crate) fn parse_osc777_notification(data: &str) -> Option<TerminalNotification> {
    let rest = data.strip_prefix("notify;")?;
    let (raw_title, raw_body) = rest.split_once(';').unwrap_or((rest, ""));
    let title = sanitize_display_text(raw_title, NOTIFICATION_MAX_TITLE_BYTES);
    let body = sanitize_display_text(raw_body, NOTIFICATION_MAX_BODY_BYTES);
    if title.is_empty() && body.is_empty() {
        return None;
    }
    Some(TerminalNotification { title, body })
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingOsc99 {
    id: String,
    title: String,
    body: String,
}

impl PendingOsc99 {
    fn is_valid(&self) -> bool {
        self.id.len() <= OSC99_MAX_ID_BYTES
            && !self.id.chars().any(is_disallowed_control)
            && self.title.len() <= NOTIFICATION_MAX_TITLE_BYTES
            && self.body.len() <= NOTIFICATION_MAX_BODY_BYTES
            && !self.title.chars().any(is_disallowed_control)
            && !self.body.chars().any(is_disallowed_control)
    }
}

/// Bounded assembler for Kitty OSC 99 single- and multi-part notifications.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Osc99Assembler {
    #[serde(deserialize_with = "deserialize_pending_osc99")]
    pending: Vec<PendingOsc99>,
}

impl Osc99Assembler {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    #[must_use]
    pub(crate) fn checkpoint_is_valid(&self) -> bool {
        if self.pending.len() > OSC99_MAX_PENDING {
            return false;
        }
        for (index, entry) in self.pending.iter().enumerate() {
            if !entry.is_valid()
                || self.pending[index + 1..]
                    .iter()
                    .any(|other| other.id == entry.id)
            {
                return false;
            }
        }
        true
    }

    /// Processes an OSC 99 payload (`<metadata>;<payload>` after `99;`).
    pub(crate) fn handle(&mut self, data: &str) -> Option<TerminalNotification> {
        let (metadata, raw_payload) = data.split_once(';')?;
        let parsed = parse_osc99_metadata(metadata)?;
        let max_bytes = if parsed.is_body {
            NOTIFICATION_MAX_BODY_BYTES
        } else {
            NOTIFICATION_MAX_TITLE_BYTES
        };

        let decoded_storage: String;
        let payload_str = if parsed.base64_encoded {
            decoded_storage = decode_osc99_base64(raw_payload, max_bytes)?;
            &decoded_storage
        } else {
            raw_payload
        };

        let sanitized = sanitize_display_text(payload_str, max_bytes);

        if parsed.done {
            let mut title = String::new();
            let mut body = String::new();
            if let Some(pos) = self.pending.iter().position(|entry| entry.id == parsed.id) {
                let existing = self.pending.remove(pos);
                title = existing.title;
                body = existing.body;
            }
            let target = if parsed.is_body {
                &mut body
            } else {
                &mut title
            };
            append_sanitized(target, &sanitized, max_bytes);
            if title.is_empty() && body.is_empty() {
                return None;
            }
            Some(TerminalNotification { title, body })
        } else {
            self.push_pending(parsed.id, parsed.is_body, &sanitized, max_bytes);
            None
        }
    }

    fn push_pending(&mut self, id: &str, is_body: bool, sanitized: &str, max_bytes: usize) {
        if let Some(existing) = self.pending.iter_mut().find(|entry| entry.id == id) {
            let target = if is_body {
                &mut existing.body
            } else {
                &mut existing.title
            };
            append_sanitized(target, sanitized, max_bytes);
            return;
        }
        if self.pending.len() >= OSC99_MAX_PENDING {
            self.pending.remove(0);
        }
        let mut entry = PendingOsc99 {
            id: id.to_owned(),
            title: String::new(),
            body: String::new(),
        };
        let target = if is_body {
            &mut entry.body
        } else {
            &mut entry.title
        };
        append_sanitized(target, sanitized, max_bytes);
        self.pending.push(entry);
    }
}

struct Osc99Metadata<'a> {
    id: &'a str,
    is_body: bool,
    done: bool,
    base64_encoded: bool,
}

fn parse_osc99_metadata(metadata: &str) -> Option<Osc99Metadata<'_>> {
    let mut part = "title";
    let mut done = true;
    let mut id = "";
    let mut base64_encoded = false;

    if !metadata.is_empty() {
        for field in metadata.split(':') {
            if field.is_empty() {
                continue;
            }
            let (key, value) = field.split_once('=')?;
            match key {
                "p" => part = value,
                "d" => match value {
                    "0" => done = false,
                    "1" => done = true,
                    _ => return None,
                },
                "i" => {
                    if value.len() > OSC99_MAX_ID_BYTES || value.chars().any(is_disallowed_control)
                    {
                        return None;
                    }
                    id = value;
                }
                "e" => match value {
                    "0" => base64_encoded = false,
                    "1" => base64_encoded = true,
                    _ => return None,
                },
                // Other Kitty OSC 99 metadata keys (urgency, focus, etc.) are
                // ignored because notifications are strictly display-only.
                _ => {}
            }
        }
    }

    let is_body = match part {
        "title" => false,
        "body" => true,
        _ => return None,
    };
    Some(Osc99Metadata {
        id,
        is_body,
        done,
        base64_encoded,
    })
}

fn append_sanitized(target: &mut String, addition: &str, max_bytes: usize) {
    if addition.is_empty() {
        return;
    }
    for ch in addition.chars() {
        if target.len().saturating_add(ch.len_utf8()) > max_bytes {
            break;
        }
        target.push(ch);
    }
}

fn decode_osc99_base64(payload: &str, max_decoded_bytes: usize) -> Option<String> {
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    if payload.len() > OSC99_MAX_BASE64_BYTES {
        return None;
    }
    let bytes = LENIENT.decode(payload).ok()?;
    if bytes.len() > max_decoded_bytes.saturating_mul(2) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn deserialize_pending_osc99<'de, D>(deserializer: D) -> Result<Vec<PendingOsc99>, D::Error>
where
    D: Deserializer<'de>,
{
    struct PendingVisitor(PhantomData<PendingOsc99>);

    impl<'de> Visitor<'de> for PendingVisitor {
        type Value = Vec<PendingOsc99>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "at most {OSC99_MAX_PENDING} pending OSC 99 notifications"
            )
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            if sequence
                .size_hint()
                .is_some_and(|length| length > OSC99_MAX_PENDING)
            {
                return Err(serde::de::Error::custom(
                    "pending OSC 99 notifications exceed checkpoint bound",
                ));
            }
            let mut entries =
                Vec::with_capacity(sequence.size_hint().unwrap_or(0).min(OSC99_MAX_PENDING));
            while let Some(entry) = sequence.next_element()? {
                if entries.len() == OSC99_MAX_PENDING {
                    return Err(serde::de::Error::custom(
                        "pending OSC 99 notifications exceed checkpoint bound",
                    ));
                }
                entries.push(entry);
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_seq(PendingVisitor(PhantomData))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc133_parses_marks_and_optional_exit_codes() {
        assert_eq!(parse_osc133("A"), Some(SemanticPromptEvent::PromptStart));
        assert_eq!(
            parse_osc133("A;aid=42;k=i"),
            Some(SemanticPromptEvent::PromptStart)
        );
        assert_eq!(parse_osc133("B"), Some(SemanticPromptEvent::CommandStart));
        assert_eq!(parse_osc133("C"), Some(SemanticPromptEvent::OutputStart));
        assert_eq!(
            parse_osc133("D"),
            Some(SemanticPromptEvent::CommandFinished { exit_code: None })
        );
        assert_eq!(
            parse_osc133("D;0"),
            Some(SemanticPromptEvent::CommandFinished { exit_code: Some(0) })
        );
        assert_eq!(
            parse_osc133("D;130;aid=42"),
            Some(SemanticPromptEvent::CommandFinished {
                exit_code: Some(130)
            })
        );
        assert_eq!(
            parse_osc133("D;aid=42"),
            Some(SemanticPromptEvent::CommandFinished { exit_code: None })
        );
        assert_eq!(parse_osc133("X"), None);
        assert_eq!(parse_osc133(""), None);
    }

    #[test]
    fn osc7_decodes_and_validates_strictly() {
        assert_eq!(
            parse_osc7("file://myhost/home/alice/my%20dir/%E4%BD%9C%E6%A5%AD"),
            Some(WorkingDirectory {
                host: Some("myhost".to_owned()),
                path: "/home/alice/my dir/作業".to_owned(),
            })
        );
        assert_eq!(
            parse_osc7("FILE:///tmp/plain"),
            Some(WorkingDirectory {
                host: None,
                path: "/tmp/plain".to_owned(),
            })
        );
        // Rejects non-file scheme, missing slash, malformed percent, invalid UTF-8,
        // control characters, BiDi overrides, and oversized payloads.
        for bad in [
            "",
            "http://example.com/a",
            "file://host-without-path",
            "file:///bad%2",
            "file:///bad%ZZ",
            "file:///bad%ff",
            "file:///bad%00nul",
            "file:///bad%1besc",
            "file:///bad%0anl",
            "file:///bad%7fdel",
            "file:///bad%c2%85c1",
            "file:///bad\u{202e}bidi",
            "file://bad%20host/tmp",
            &format!("file:///{}", "a".repeat(OSC7_MAX_BYTES)),
            &format!("file://{}/tmp", "h".repeat(OSC7_MAX_HOST_BYTES + 1)),
        ] {
            assert_eq!(parse_osc7(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn osc9_progress_parses_all_states_and_clamps_values() {
        assert_eq!(
            parse_osc9_progress("0", Some(50)),
            Some(ProgressReport {
                state: ProgressState::Hidden,
                progress: None,
            })
        );
        assert_eq!(
            parse_osc9_progress("1", None),
            Some(ProgressReport {
                state: ProgressState::Normal,
                progress: Some(0),
            })
        );
        assert_eq!(
            parse_osc9_progress("1;42", None),
            Some(ProgressReport {
                state: ProgressState::Normal,
                progress: Some(42),
            })
        );
        assert_eq!(
            parse_osc9_progress("1;9999999999999999999999", None),
            Some(ProgressReport {
                state: ProgressState::Normal,
                progress: Some(100),
            })
        );
        assert_eq!(
            parse_osc9_progress("2", Some(75)),
            Some(ProgressReport {
                state: ProgressState::Error,
                progress: Some(75),
            })
        );
        assert_eq!(
            parse_osc9_progress("3;80", Some(75)),
            Some(ProgressReport {
                state: ProgressState::Indeterminate,
                progress: None,
            })
        );
        assert_eq!(
            parse_osc9_progress("4", Some(33)),
            Some(ProgressReport {
                state: ProgressState::Paused,
                progress: Some(33),
            })
        );
        assert_eq!(parse_osc9_progress("5;10", None), None);
        assert_eq!(parse_osc9_progress("1;-5", None), None);
        assert_eq!(parse_osc9_progress("1;abc", None), None);
    }

    #[test]
    fn notifications_sanitize_controls_and_enforce_bounds() {
        assert_eq!(
            parse_osc9_notification("build\u{0085}done\u{202e}"),
            Some(TerminalNotification {
                title: String::new(),
                body: "builddone".to_owned(),
            })
        );
        assert_eq!(parse_osc9_notification("\u{009b}   "), None);

        assert_eq!(
            parse_osc777_notification("notify;Build;a;b;c"),
            Some(TerminalNotification {
                title: "Build".to_owned(),
                body: "a;b;c".to_owned(),
            })
        );
        assert_eq!(parse_osc777_notification("other;a;b"), None);

        let mut osc99 = Osc99Assembler::default();
        assert_eq!(osc99.handle("i=job1:d=0:p=title;Cargo"), None);
        assert_eq!(
            osc99.handle("i=job1:d=1:p=body:e=1;b2sK\x00".trim_end_matches('\0')),
            Some(TerminalNotification {
                title: "Cargo".to_owned(),
                body: "ok".to_owned(),
            })
        );
        assert!(osc99.is_empty());

        let long_body = "x".repeat(NOTIFICATION_MAX_BODY_BYTES + 200);
        let notif = parse_osc9_notification(&long_body).unwrap();
        assert_eq!(notif.body.len(), NOTIFICATION_MAX_BODY_BYTES);
    }
}
