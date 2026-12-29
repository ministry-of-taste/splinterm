//! Pure Quick-Select / hint scanner and deterministic prefix-free label allocator.
//!
//! Scans visible terminal cell text and OSC 8 hyperlinks for:
//! - URLs restricted to the strict `http://`, `https://`, and `mailto:` allowlist
//! - File paths (absolute, `~/`, `./`, `../`, and `dir/file` paths with optional `:line[:col]`)
//! - Git SHAs (7..=40 lowercase hexadecimal hashes)
//! - IPv4 and IPv6 addresses
//! - UUIDs
//! - Bounded custom `regex-lite` patterns (capped at 64 KiB compiled NFA size)

use std::{
    collections::HashSet,
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
    str::FromStr as _,
    sync::Arc,
};

use regex_lite::{Regex, RegexBuilder};

/// Default home-row-first hint label alphabet.
pub const DEFAULT_HINT_ALPHABET: &str = "asdfghjklqwertyuiopzxcvbnm";

/// Maximum compiled NFA size per custom `regex-lite` hint pattern (64 KiB).
pub const MAX_CUSTOM_PATTERN_COMPILED_BYTES: usize = 64 * 1024;

/// Maximum UTF-8 source length for one custom hint pattern.
pub const MAX_CUSTOM_PATTERN_SOURCE_BYTES: usize = 512;

/// Maximum number of custom hint patterns configured simultaneously.
pub const MAX_CUSTOM_HINT_PATTERNS: usize = 16;

/// Maximum number of hints allocated for a single viewport scan.
pub const MAX_HINTS: usize = 256;

/// Maximum UTF-8 bytes allowed for one URL or hyperlink target.
pub const MAX_URL_BYTES: usize = 2048;

/// Maximum UTF-8 bytes scanned from a single logical line.
const MAX_LINE_SCAN_BYTES: usize = 32 * 1024;

/// Category of a detected Quick-Select hint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HintKind {
    Osc8Hyperlink,
    Url,
    Custom(String),
    Uuid,
    Ipv6,
    Ipv4,
    FilePath,
    GitSha,
}

impl HintKind {
    const fn priority(&self) -> u8 {
        match self {
            Self::Osc8Hyperlink => 0,
            Self::Url => 1,
            Self::Custom(_) => 2,
            Self::Uuid => 3,
            Self::Ipv6 => 4,
            Self::Ipv4 => 5,
            Self::FilePath => 6,
            Self::GitSha => 7,
        }
    }

    /// Whether this hint represents an openable allowlisted URL.
    #[must_use]
    pub const fn is_url(&self) -> bool {
        matches!(self, Self::Osc8Hyperlink | Self::Url)
    }
}

/// One cell-coordinate range on a single visible row (half-open `[start_col, end_col)`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HintSpan {
    pub row: usize,
    pub start_col: usize,
    pub end_col: usize,
}

/// One visible terminal cell supplied to the hint scanner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HintCell<'a> {
    pub col: usize,
    /// Cell display width (`1` or `2`; wide continuation cells have width `0` and empty text).
    pub width: usize,
    pub text: &'a str,
    /// Optional OSC 8 hyperlink URI attached to this cell.
    pub hyperlink: Option<&'a str>,
}

/// One visible terminal row supplied to the hint scanner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HintRow<'a> {
    pub row: usize,
    pub cells: &'a [HintCell<'a>],
    /// True when this row is a soft-wrapped continuation of the previous visible row.
    pub wrapped_from_previous: bool,
}

/// One detected Quick-Select target with its assigned prefix-free label.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HintMatch {
    /// Deterministic prefix-free label (e.g. `"a"`, `"s"`, `"fa"`).
    pub label: String,
    pub kind: HintKind,
    /// Extracted value to copy, paste, or open (for OSC 8, the validated URI).
    pub text: String,
    /// One or more visible row spans covered by this hint.
    pub spans: Vec<HintSpan>,
}

/// Errors from validating custom hint patterns or alphabets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HintConfigError {
    EmptyPatternName,
    InvalidPatternName(String),
    EmptyPattern,
    PatternTooLong { bytes: usize, max: usize },
    InvalidRegex { name: String, message: String },
    TooManyPatterns { max: usize },
    InvalidAlphabet(String),
}

impl fmt::Display for HintConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPatternName => formatter.write_str("hint pattern name must not be empty"),
            Self::InvalidPatternName(name) => write!(
                formatter,
                "hint pattern name {name:?} must contain only ASCII letters, digits, '-', or '_'"
            ),
            Self::EmptyPattern => formatter.write_str("hint pattern must not be empty"),
            Self::PatternTooLong { bytes, max } => {
                write!(formatter, "hint pattern is {bytes} bytes; maximum is {max}")
            }
            Self::InvalidRegex { name, message } => {
                write!(formatter, "invalid hint regex {name:?}: {message}")
            }
            Self::TooManyPatterns { max } => {
                write!(formatter, "too many custom hint patterns; maximum is {max}")
            }
            Self::InvalidAlphabet(reason) => write!(formatter, "invalid hint alphabet: {reason}"),
        }
    }
}

impl std::error::Error for HintConfigError {}

/// One validated, bounded custom `regex-lite` hint pattern.
#[derive(Clone, Debug)]
pub struct HintPattern {
    name: String,
    source: String,
    regex: Regex,
}

impl PartialEq for HintPattern {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.source == other.source
    }
}

impl Eq for HintPattern {}

impl HintPattern {
    /// Compiles and validates a custom hint pattern under the 64 KiB NFA cap.
    ///
    /// # Errors
    ///
    /// Returns [`HintConfigError`] when the name is invalid, the pattern is
    /// empty or exceeds size bounds, or `regex-lite` rejects it.
    pub fn new(
        name: impl Into<String>,
        pattern: impl Into<String>,
    ) -> Result<Self, HintConfigError> {
        let name = name.into();
        let source = pattern.into();
        if name.is_empty() {
            return Err(HintConfigError::EmptyPatternName);
        }
        if name.len() > 64
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(HintConfigError::InvalidPatternName(name));
        }
        if source.is_empty() {
            return Err(HintConfigError::EmptyPattern);
        }
        if source.len() > MAX_CUSTOM_PATTERN_SOURCE_BYTES {
            return Err(HintConfigError::PatternTooLong {
                bytes: source.len(),
                max: MAX_CUSTOM_PATTERN_SOURCE_BYTES,
            });
        }
        let regex = RegexBuilder::new(&source)
            .size_limit(MAX_CUSTOM_PATTERN_COMPILED_BYTES)
            .build()
            .map_err(|error| HintConfigError::InvalidRegex {
                name: name.clone(),
                message: error.to_string(),
            })?;
        Ok(Self {
            name,
            source,
            regex,
        })
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct HintScannerConfigInner {
    alphabet: String,
    custom_patterns: Vec<HintPattern>,
}

/// Configuration for Quick-Select scanning and label allocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HintScannerConfig {
    inner: Arc<HintScannerConfigInner>,
}

impl Default for HintScannerConfig {
    fn default() -> Self {
        Self {
            inner: Arc::new(HintScannerConfigInner {
                alphabet: DEFAULT_HINT_ALPHABET.to_owned(),
                custom_patterns: Vec::new(),
            }),
        }
    }
}

impl HintScannerConfig {
    /// Validates and sets a custom hint label alphabet.
    ///
    /// # Errors
    ///
    /// Returns [`HintConfigError::InvalidAlphabet`] when the alphabet has fewer
    /// than 2 symbols, exceeds 64 symbols, contains non-ASCII-alphanumeric or
    /// uppercase characters, or repeats a character.
    pub fn with_alphabet(mut self, alphabet: &str) -> Result<Self, HintConfigError> {
        validate_alphabet(alphabet)?;
        alphabet.clone_into(&mut Arc::make_mut(&mut self.inner).alphabet);
        Ok(self)
    }

    /// Adds one bounded custom `regex-lite` pattern.
    ///
    /// # Errors
    ///
    /// Returns [`HintConfigError::TooManyPatterns`] when adding exceeds
    /// [`MAX_CUSTOM_HINT_PATTERNS`].
    pub fn add_pattern(&mut self, pattern: HintPattern) -> Result<(), HintConfigError> {
        let inner = Arc::make_mut(&mut self.inner);
        if inner.custom_patterns.len() >= MAX_CUSTOM_HINT_PATTERNS {
            return Err(HintConfigError::TooManyPatterns {
                max: MAX_CUSTOM_HINT_PATTERNS,
            });
        }
        inner.custom_patterns.push(pattern);
        Ok(())
    }

    #[must_use]
    pub fn alphabet(&self) -> &str {
        &self.inner.alphabet
    }

    #[must_use]
    pub fn custom_patterns(&self) -> &[HintPattern] {
        &self.inner.custom_patterns
    }
}

/// Validates a hint label alphabet: 2..=64 unique ASCII lowercase letters or digits.
///
/// # Errors
///
/// Returns [`HintConfigError::InvalidAlphabet`] on any violation.
pub fn validate_alphabet(alphabet: &str) -> Result<(), HintConfigError> {
    if alphabet.len() < 2 {
        return Err(HintConfigError::InvalidAlphabet(
            "must contain at least 2 characters".to_owned(),
        ));
    }
    if alphabet.len() > 64 {
        return Err(HintConfigError::InvalidAlphabet(
            "must contain at most 64 characters".to_owned(),
        ));
    }
    let mut seen = HashSet::with_capacity(alphabet.len());
    for byte in alphabet.bytes() {
        if !(byte.is_ascii_lowercase() || byte.is_ascii_digit()) {
            return Err(HintConfigError::InvalidAlphabet(
                "must contain only ASCII lowercase letters or digits".to_owned(),
            ));
        }
        if !seen.insert(byte) {
            return Err(HintConfigError::InvalidAlphabet(format!(
                "duplicate symbol {:?}",
                char::from(byte)
            )));
        }
    }
    Ok(())
}

/// Strict URL allowlist shared by Quick-Select and OSC 8 hyperlinks.
///
/// Allows ONLY `http://`, `https://`, and `mailto:` targets without control
/// characters, whitespace, or bidi controls. Forbids `file://`, `javascript:`,
/// `data:`, `ssh://`, and all other schemes.
#[must_use]
pub fn is_allowed_url(url: &str) -> bool {
    if url.is_empty() || url.len() > MAX_URL_BYTES {
        return false;
    }
    if url.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(
                ch,
                '\u{061c}'
                    | '\u{200e}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
    }) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        return !authority.is_empty()
            && !authority.starts_with('.')
            && !authority.starts_with(':')
            && authority.bytes().any(|byte| byte.is_ascii_alphanumeric());
    }
    if let Some(rest) = lower.strip_prefix("mailto:") {
        let address = rest.split('?').next().unwrap_or("");
        if let Some((local, domain)) = address.split_once('@') {
            return !local.is_empty()
                && !domain.is_empty()
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && domain.contains('.');
        }
    }
    false
}

/// Allocates `count` deterministic, strictly prefix-free labels over `alphabet`.
///
/// No returned label is a prefix of any other returned label. Earlier indices
/// receive single-character home-row labels whenever capacity permits.
/// Returns an empty vector if `count == 0` or `alphabet` has fewer than 2 unique
/// characters.
#[must_use]
pub fn allocate_labels(count: usize, alphabet: &str) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let mut symbols = Vec::new();
    let mut seen = HashSet::new();
    for ch in alphabet.chars() {
        if seen.insert(ch) {
            symbols.push(ch);
        }
    }
    if symbols.len() < 2 {
        return Vec::new();
    }

    let mut leaves: Vec<String> = symbols.iter().map(ToString::to_string).collect();
    while leaves.len() < count {
        // Expand the rightmost shortest label so earlier home-row symbols stay 1-key hits
        // while keeping maximum label length minimal.
        let min_len = leaves.iter().map(String::len).min().unwrap_or(1);
        let Some(expand_index) = leaves.iter().rposition(|label| label.len() == min_len) else {
            break;
        };
        let prefix = leaves.remove(expand_index);
        for &ch in &symbols {
            let mut next = String::with_capacity(prefix.len() + ch.len_utf8());
            next.push_str(&prefix);
            next.push(ch);
            leaves.push(next);
        }
    }
    leaves.truncate(count);
    leaves
}

/// Result of matching a user's typed Quick-Select prefix against active hints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HintPrefixMatch {
    /// Exact match at the given index in the `hints` slice.
    Exact(usize),
    /// Partial prefix matching `remaining` candidate hints.
    Prefix { remaining: usize },
    /// No hint starts with the typed prefix.
    NoMatch,
}

/// Evaluates `typed` against a slice of prefix-free [`HintMatch`] values.
#[must_use]
pub fn match_hint_prefix(hints: &[HintMatch], typed: &str) -> HintPrefixMatch {
    if typed.is_empty() {
        return if hints.is_empty() {
            HintPrefixMatch::NoMatch
        } else {
            HintPrefixMatch::Prefix {
                remaining: hints.len(),
            }
        };
    }
    let mut prefix_count = 0usize;
    for (index, hint) in hints.iter().enumerate() {
        if hint.label == typed {
            return HintPrefixMatch::Exact(index);
        }
        if hint.label.starts_with(typed) {
            prefix_count += 1;
        }
    }
    if prefix_count > 0 {
        HintPrefixMatch::Prefix {
            remaining: prefix_count,
        }
    } else {
        HintPrefixMatch::NoMatch
    }
}

/// Scans visible terminal rows (with soft-wrap joining and OSC 8 hyperlinks)
/// and returns up to [`MAX_HINTS`] labeled [`HintMatch`] targets.
#[must_use]
pub fn scan_visible_rows(rows: &[HintRow<'_>], config: &HintScannerConfig) -> Vec<HintMatch> {
    let mut groups: Vec<Vec<&HintRow<'_>>> = Vec::new();
    for row in rows {
        if row.wrapped_from_previous
            && let Some(last) = groups.last_mut()
        {
            last.push(row);
            continue;
        }
        groups.push(vec![row]);
    }

    let mut raw_matches: Vec<RawMatch> = Vec::new();
    for group in groups {
        let mut line = LogicalLine::from_rows(&group);
        line.scan_into(config, &mut raw_matches);
    }

    raw_matches.truncate(MAX_HINTS);
    let labels = allocate_labels(raw_matches.len(), config.alphabet());
    raw_matches
        .into_iter()
        .zip(labels)
        .map(|(matched, label)| HintMatch {
            label,
            kind: matched.kind,
            text: matched.text,
            spans: matched.spans,
        })
        .collect()
}

/// Convenience scanner for plain lines of text (each line becomes one unwrapped row).
#[must_use]
pub fn scan_plain_lines(lines: &[&str], config: &HintScannerConfig) -> Vec<HintMatch> {
    let mut cell_storage: Vec<Vec<(usize, String)>> = Vec::with_capacity(lines.len());
    for line in lines {
        let mut cells = Vec::new();
        for (col, ch) in line.chars().enumerate() {
            cells.push((col, ch.to_string()));
        }
        cell_storage.push(cells);
    }
    let row_cells: Vec<Vec<HintCell<'_>>> = cell_storage
        .iter()
        .map(|cells| {
            cells
                .iter()
                .map(|(col, text)| HintCell {
                    col: *col,
                    width: 1,
                    text: text.as_str(),
                    hyperlink: None,
                })
                .collect()
        })
        .collect();
    let rows: Vec<HintRow<'_>> = row_cells
        .iter()
        .enumerate()
        .map(|(row, cells)| HintRow {
            row,
            cells: cells.as_slice(),
            wrapped_from_previous: false,
        })
        .collect();
    scan_visible_rows(&rows, config)
}

#[derive(Debug)]
struct RawMatch {
    kind: HintKind,
    text: String,
    spans: Vec<HintSpan>,
}

#[derive(Clone, Debug)]
struct Candidate {
    start_byte: usize,
    end_byte: usize,
    kind: HintKind,
    text: String,
}

#[derive(Clone, Copy, Debug)]
struct CellMapping {
    byte_start: usize,
    byte_end: usize,
    row: usize,
    col: usize,
    width: usize,
}

struct LogicalLine<'a> {
    text: String,
    cells: Vec<CellMapping>,
    osc8_runs: Vec<(usize, usize, &'a str)>,
}

impl<'a> LogicalLine<'a> {
    fn from_rows(rows: &[&HintRow<'a>]) -> Self {
        let mut text = String::new();
        let mut cells = Vec::new();
        let mut osc8_runs: Vec<(usize, usize, &'a str)> = Vec::new();
        let mut active_osc8: Option<(usize, usize, &'a str)> = None;

        for row in rows {
            for cell in row.cells {
                if cell.width == 0 {
                    continue;
                }
                let cell_text = if cell.text.is_empty() { " " } else { cell.text };
                if text.len() + cell_text.len() > MAX_LINE_SCAN_BYTES {
                    break;
                }
                let byte_start = text.len();
                text.push_str(cell_text);
                let byte_end = text.len();
                cells.push(CellMapping {
                    byte_start,
                    byte_end,
                    row: row.row,
                    col: cell.col,
                    width: cell.width,
                });

                match (active_osc8, cell.hyperlink) {
                    (Some((start, _, uri)), Some(next_uri)) if uri == next_uri => {
                        active_osc8 = Some((start, byte_end, uri));
                    }
                    (Some(finished), Some(next_uri)) => {
                        osc8_runs.push(finished);
                        active_osc8 = Some((byte_start, byte_end, next_uri));
                    }
                    (Some(finished), None) => {
                        osc8_runs.push(finished);
                        active_osc8 = None;
                    }
                    (None, Some(next_uri)) => {
                        active_osc8 = Some((byte_start, byte_end, next_uri));
                    }
                    (None, None) => {}
                }
            }
        }
        if let Some(finished) = active_osc8 {
            osc8_runs.push(finished);
        }

        Self {
            text,
            cells,
            osc8_runs,
        }
    }

    fn scan_into(&mut self, config: &HintScannerConfig, output: &mut Vec<RawMatch>) {
        let mut candidates = Vec::new();

        for &(start_byte, end_byte, uri) in &self.osc8_runs {
            if is_allowed_url(uri) && start_byte < end_byte {
                candidates.push(Candidate {
                    start_byte,
                    end_byte,
                    kind: HintKind::Osc8Hyperlink,
                    text: uri.to_owned(),
                });
            }
        }

        scan_urls(&self.text, &mut candidates);
        for custom in config.custom_patterns() {
            for found in custom.regex.find_iter(&self.text) {
                if found.start() < found.end() {
                    candidates.push(Candidate {
                        start_byte: found.start(),
                        end_byte: found.end(),
                        kind: HintKind::Custom(custom.name.clone()),
                        text: found.as_str().to_owned(),
                    });
                }
            }
        }
        scan_uuids(&self.text, &mut candidates);
        scan_ipv6(&self.text, &mut candidates);
        scan_ipv4(&self.text, &mut candidates);
        scan_paths(&self.text, &mut candidates);
        scan_git_shas(&self.text, &mut candidates);

        // Deterministic overlap resolution:
        // earlier start wins; on tie, higher priority wins; on tie, longer match wins.
        candidates.sort_by(|left, right| {
            left.start_byte
                .cmp(&right.start_byte)
                .then_with(|| left.kind.priority().cmp(&right.kind.priority()))
                .then_with(|| right.end_byte.cmp(&left.end_byte))
        });

        let mut accepted: Vec<Candidate> = Vec::new();
        for candidate in candidates {
            if accepted.iter().any(|existing| {
                candidate.start_byte < existing.end_byte && existing.start_byte < candidate.end_byte
            }) {
                continue;
            }
            accepted.push(candidate);
        }

        for candidate in accepted {
            let spans = self.byte_range_to_spans(candidate.start_byte, candidate.end_byte);
            if !spans.is_empty() {
                output.push(RawMatch {
                    kind: candidate.kind,
                    text: candidate.text,
                    spans,
                });
            }
        }
    }

    fn byte_range_to_spans(&self, start_byte: usize, end_byte: usize) -> Vec<HintSpan> {
        let mut spans: Vec<HintSpan> = Vec::new();
        for cell in &self.cells {
            if cell.byte_end <= start_byte {
                continue;
            }
            if cell.byte_start >= end_byte {
                break;
            }
            let cell_end = cell.col + cell.width;
            if let Some(last) = spans.last_mut()
                && last.row == cell.row
                && last.end_col == cell.col
            {
                last.end_col = cell_end;
                continue;
            }
            spans.push(HintSpan {
                row: cell.row,
                start_col: cell.col,
                end_col: cell_end,
            });
        }
        spans
    }
}

fn scan_urls(text: &str, out: &mut Vec<Candidate>) {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let matched_prefix = ["https://", "http://", "mailto:"].iter().find(|prefix| {
            bytes[index..]
                .get(..prefix.len())
                .is_some_and(|slice| slice.eq_ignore_ascii_case(prefix.as_bytes()))
        });
        let Some(prefix) = matched_prefix else {
            index += 1;
            continue;
        };
        if index > 0 && is_scheme_word_char(bytes[index - 1]) {
            index += prefix.len();
            continue;
        }
        let mut end = index + prefix.len();
        while end < bytes.len() {
            let byte = bytes[end];
            if byte.is_ascii_whitespace()
                || byte.is_ascii_control()
                || matches!(byte, b'<' | b'>' | b'"' | b'\'' | b'`')
            {
                break;
            }
            end += 1;
        }
        let trimmed = trim_url_trailing_punctuation(&text[index..end]);
        let trimmed_end = index + trimmed.len();
        if is_allowed_url(trimmed) {
            out.push(Candidate {
                start_byte: index,
                end_byte: trimmed_end,
                kind: HintKind::Url,
                text: trimmed.to_owned(),
            });
            index = trimmed_end;
        } else {
            index += prefix.len();
        }
    }
}

fn is_scheme_word_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.' | b'_')
}

fn trim_url_trailing_punctuation(mut url: &str) -> &str {
    loop {
        let Some(last) = url.as_bytes().last().copied() else {
            break;
        };
        let should_strip = match last {
            b'.' | b',' | b';' | b':' | b'!' | b'?' => true,
            b')' => {
                url.bytes().filter(|&b| b == b')').count()
                    > url.bytes().filter(|&b| b == b'(').count()
            }
            b']' => {
                url.bytes().filter(|&b| b == b']').count()
                    > url.bytes().filter(|&b| b == b'[').count()
            }
            b'}' => {
                url.bytes().filter(|&b| b == b'}').count()
                    > url.bytes().filter(|&b| b == b'{').count()
            }
            _ => false,
        };
        if should_strip {
            url = &url[..url.len() - 1];
        } else {
            break;
        }
    }
    url
}

fn scan_uuids(text: &str, out: &mut Vec<Candidate>) {
    let bytes = text.as_bytes();
    if bytes.len() < 36 {
        return;
    }
    let mut index = 0usize;
    while index + 36 <= bytes.len() {
        if is_uuid_at(bytes, index)
            && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric())
            && (index + 36 == bytes.len() || !bytes[index + 36].is_ascii_alphanumeric())
        {
            out.push(Candidate {
                start_byte: index,
                end_byte: index + 36,
                kind: HintKind::Uuid,
                text: text[index..index + 36].to_owned(),
            });
            index += 36;
        } else {
            index += 1;
        }
    }
}

fn is_uuid_at(bytes: &[u8], start: usize) -> bool {
    let slice = &bytes[start..start + 36];
    for (offset, &byte) in slice.iter().enumerate() {
        let expected_dash = matches!(offset, 8 | 13 | 18 | 23);
        if expected_dash {
            if byte != b'-' {
                return false;
            }
        } else if !byte.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn scan_ipv4(text: &str, out: &mut Vec<Candidate>) {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'.') {
            index += 1;
            continue;
        }
        let mut end = index;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
            end += 1;
        }
        let candidate = &text[index..end];
        if candidate.bytes().filter(|&b| b == b'.').count() == 3
            && Ipv4Addr::from_str(candidate).is_ok()
            && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric())
        {
            let mut full_end = end;
            // Optional :port or /cidr suffix
            if bytes.get(full_end) == Some(&b':') {
                let port_start = full_end + 1;
                let mut port_end = port_start;
                while port_end < bytes.len() && bytes[port_end].is_ascii_digit() {
                    port_end += 1;
                }
                if port_end > port_start
                    && text[port_start..port_end].parse::<u16>().is_ok()
                    && (port_end == bytes.len() || !bytes[port_end].is_ascii_alphanumeric())
                {
                    full_end = port_end;
                }
            } else if bytes.get(full_end) == Some(&b'/') {
                let cidr_start = full_end + 1;
                let mut cidr_end = cidr_start;
                while cidr_end < bytes.len() && bytes[cidr_end].is_ascii_digit() {
                    cidr_end += 1;
                }
                if cidr_end > cidr_start
                    && text[cidr_start..cidr_end]
                        .parse::<u8>()
                        .is_ok_and(|prefix| prefix <= 32)
                    && (cidr_end == bytes.len() || !bytes[cidr_end].is_ascii_alphanumeric())
                {
                    full_end = cidr_end;
                }
            }
            out.push(Candidate {
                start_byte: index,
                end_byte: full_end,
                kind: HintKind::Ipv4,
                text: text[index..full_end].to_owned(),
            });
            index = full_end;
        } else {
            index = end;
        }
    }
}

fn scan_ipv6(text: &str, out: &mut Vec<Candidate>) {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        let bracketed = bytes[index] == b'[';
        if bracketed {
            if let Some(close_rel) = bytes[index + 1..].iter().position(|&b| b == b']') {
                let close = index + 1 + close_rel;
                let inner = &text[index + 1..close];
                if inner.contains(':') && Ipv6Addr::from_str(inner).is_ok() {
                    let mut full_end = close + 1;
                    if bytes.get(full_end) == Some(&b':') {
                        let port_start = full_end + 1;
                        let mut port_end = port_start;
                        while port_end < bytes.len() && bytes[port_end].is_ascii_digit() {
                            port_end += 1;
                        }
                        if port_end > port_start
                            && text[port_start..port_end].parse::<u16>().is_ok()
                        {
                            full_end = port_end;
                        }
                    }
                    out.push(Candidate {
                        start_byte: index,
                        end_byte: full_end,
                        kind: HintKind::Ipv6,
                        text: text[index..full_end].to_owned(),
                    });
                    index = full_end;
                    continue;
                }
            }
            index += 1;
            continue;
        }
        if !(bytes[index].is_ascii_hexdigit() || bytes[index] == b':') {
            index += 1;
            continue;
        }
        if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b':') {
            index += 1;
            continue;
        }
        let mut end = index;
        while end < bytes.len()
            && (bytes[end].is_ascii_hexdigit() || matches!(bytes[end], b':' | b'.'))
        {
            end += 1;
        }
        let mut slice = &text[index..end];
        // Strip trailing single ':' (e.g. "fe80::1:") without stripping "::"
        while slice.ends_with(':') && !slice.ends_with("::") {
            slice = &slice[..slice.len() - 1];
        }
        if slice.bytes().filter(|&b| b == b':').count() >= 2
            && slice.len() >= 2
            && Ipv6Addr::from_str(slice).is_ok()
            && (index + slice.len() == bytes.len()
                || !bytes[index + slice.len()].is_ascii_alphanumeric())
        {
            out.push(Candidate {
                start_byte: index,
                end_byte: index + slice.len(),
                kind: HintKind::Ipv6,
                text: slice.to_owned(),
            });
            index += slice.len();
        } else {
            index = end;
        }
    }
}

fn scan_paths(text: &str, out: &mut Vec<Candidate>) {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        // Skip whitespace and opening delimiters.
        if !is_path_start(bytes, index) {
            index += 1;
            continue;
        }
        let mut end = index;
        while end < bytes.len() && is_path_char(bytes[end]) {
            end += 1;
        }
        let mut candidate = &text[index..end];
        while let Some(last) = candidate.as_bytes().last().copied() {
            if matches!(last, b'.' | b',' | b';' | b':' | b')' | b']' | b'}') {
                candidate = &candidate[..candidate.len() - 1];
            } else {
                break;
            }
        }
        if looks_like_file_path(candidate) {
            let final_end = index + candidate.len();
            out.push(Candidate {
                start_byte: index,
                end_byte: final_end,
                kind: HintKind::FilePath,
                text: candidate.to_owned(),
            });
            index = final_end;
        } else {
            index = end.max(index + 1);
        }
    }
}

fn is_path_start(bytes: &[u8], index: usize) -> bool {
    if index > 0 {
        let prev = bytes[index - 1];
        if !prev.is_ascii_whitespace()
            && !matches!(
                prev,
                b'(' | b'[' | b'{' | b'"' | b'\'' | b'`' | b'=' | b',' | b':'
            )
        {
            return false;
        }
    }
    let byte = bytes[index];
    if byte == b'/' {
        return bytes
            .get(index + 1)
            .is_some_and(|&next| is_path_component_char(next));
    }
    if byte == b'~' {
        return bytes.get(index + 1) == Some(&b'/');
    }
    if byte == b'.' {
        return bytes.get(index + 1) == Some(&b'/')
            || (bytes.get(index + 1) == Some(&b'.') && bytes.get(index + 2) == Some(&b'/'));
    }
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_path_component_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'+' | b'@')
}

fn is_path_char(byte: u8) -> bool {
    is_path_component_char(byte) || matches!(byte, b'/' | b'~' | b':')
}

fn looks_like_file_path(value: &str) -> bool {
    if value.len() < 3 || !value.contains('/') || value.contains("://") || value.starts_with("//") {
        return false;
    }
    // Strip optional :line or :line:col suffix for structural validation.
    let base = strip_line_col_suffix(value);
    if base.is_empty() || base.ends_with('/') {
        return false;
    }
    if base.starts_with('/')
        || base.starts_with("~/")
        || base.starts_with("./")
        || base.starts_with("../")
    {
        return base.bytes().any(|b| b.is_ascii_alphanumeric());
    }
    // Relative path without leading ./ must have at least two non-empty segments
    // and not look like a date/fraction (e.g. 12/31 or 3/4).
    let segments: Vec<&str> = base.split('/').collect();
    if segments.len() < 2 || segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    let all_numeric = segments
        .iter()
        .all(|segment| segment.bytes().all(|b| b.is_ascii_digit()));
    if all_numeric {
        return false;
    }
    // Relative paths are accepted when they have >= 2 slashes (a/b/c) or a file extension / line suffix.
    segments.len() >= 3
        || segments.last().is_some_and(|leaf| leaf.contains('.'))
        || base.len() < value.len()
}

fn strip_line_col_suffix(value: &str) -> &str {
    let mut trimmed = value;
    for _ in 0..2 {
        if let Some((prefix, suffix)) = trimmed.rsplit_once(':')
            && !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && !prefix.is_empty()
        {
            trimmed = prefix;
        } else {
            break;
        }
    }
    trimmed
}

fn scan_git_shas(text: &str, out: &mut Vec<Candidate>) {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if !is_lower_hex(bytes[index]) {
            index += 1;
            continue;
        }
        if index > 0 && is_sha_adjacent(bytes[index - 1]) {
            index += 1;
            continue;
        }
        let mut end = index;
        while end < bytes.len() && is_lower_hex(bytes[end]) {
            end += 1;
        }
        let len = end - index;
        let trailing_ok = end == bytes.len() || !is_sha_adjacent(bytes[end]);
        if trailing_ok && (7..=40).contains(&len) {
            let slice = &text[index..end];
            let has_hex_letter = slice.bytes().any(|b| (b'a'..=b'f').contains(&b));
            let has_digit = slice.bytes().any(|b| b.is_ascii_digit());
            // Require at least one digit + one hex letter (or full 40-char SHA) to
            // avoid matching ordinary lowercase words like "deadbeef" -> wait: "deadbeef"
            // has no digits; real git SHAs of length 7..39 almost always contain both,
            // while 40-char exact hex is always accepted.
            if (has_hex_letter && has_digit) || len == 40 {
                out.push(Candidate {
                    start_byte: index,
                    end_byte: end,
                    kind: HintKind::GitSha,
                    text: slice.to_owned(),
                });
            }
        }
        index = end;
    }
}

const fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
}

const fn is_sha_adjacent(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_allowlist_permits_only_http_https_and_mailto() {
        for allowed in [
            "https://example.com/path?a=1#frag",
            "http://localhost:8080/health",
            "HTTPS://Example.ORG/test",
            "mailto:alice@example.org",
            "mailto:alice+tag@sub.example.org?subject=hi",
        ] {
            assert!(is_allowed_url(allowed), "{allowed}");
        }
        for forbidden in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>",
            "ssh://host/path",
            "ftp://example.com/file",
            "https://",
            "https://example.com/has space",
            "https://example.com/\x1b[31m",
            "https://example.com/\u{202e}spoof",
            "mailto:not-an-address",
            "mailto:user@localhost",
        ] {
            assert!(!is_allowed_url(forbidden), "{forbidden}");
        }
    }

    #[test]
    fn allocator_produces_deterministic_strictly_prefix_free_home_row_labels() {
        for alphabet in [DEFAULT_HINT_ALPHABET, "asdf", "ab"] {
            for count in [0, 1, 2, 4, 9, 26, 27, 64, 128, MAX_HINTS] {
                let labels = allocate_labels(count, alphabet);
                assert_eq!(labels.len(), count, "alphabet={alphabet} count={count}");
                assert_eq!(labels, allocate_labels(count, alphabet));
                let unique: HashSet<&str> = labels.iter().map(String::as_str).collect();
                assert_eq!(unique.len(), count);
                for (i, a) in labels.iter().enumerate() {
                    for (j, b) in labels.iter().enumerate() {
                        if i != j {
                            assert!(
                                !b.starts_with(a.as_str()),
                                "prefix collision: {a:?} is prefix of {b:?} (count={count}, alphabet={alphabet})"
                            );
                        }
                    }
                }
            }
        }
        let small = allocate_labels(5, DEFAULT_HINT_ALPHABET);
        assert_eq!(small, vec!["a", "s", "d", "f", "g"]);
    }

    #[test]
    fn scans_urls_paths_shas_ips_uuids_and_custom_patterns() {
        let mut config = HintScannerConfig::default();
        config
            .add_pattern(HintPattern::new("ticket", r"PROJ-[0-9]{3,6}").unwrap())
            .unwrap();
        let lines = [
            "See https://example.com/docs(1). and mailto:ops@example.com, NOT file:///etc/passwd",
            "Edit src/main.rs:42:10 or /var/log/syslog or ~/notes/todo.md",
            "Commit 2782d555654f64e5600406af8071c90ca90e1dd6 short 89bebd24",
            "IPv4 192.168.1.42:8443 invalid 999.1.2.3 IPv6 [fe80::1]:443 and 2001:db8::1",
            "UUID 11111111-1111-4111-8111-111111111111 ticket PROJ-404",
        ];
        let hints = scan_plain_lines(&lines, &config);
        let pairs: Vec<(HintKind, &str)> = hints
            .iter()
            .map(|hint| (hint.kind.clone(), hint.text.as_str()))
            .collect();

        assert!(pairs.contains(&(HintKind::Url, "https://example.com/docs(1)")));
        assert!(pairs.contains(&(HintKind::Url, "mailto:ops@example.com")));
        assert!(!hints.iter().any(|h| h.text.contains("file://")));
        assert!(pairs.contains(&(HintKind::FilePath, "src/main.rs:42:10")));
        assert!(pairs.contains(&(HintKind::FilePath, "/var/log/syslog")));
        assert!(pairs.contains(&(HintKind::FilePath, "~/notes/todo.md")));
        assert!(pairs.contains(&(HintKind::GitSha, "2782d555654f64e5600406af8071c90ca90e1dd6")));
        assert!(pairs.contains(&(HintKind::GitSha, "89bebd24")));
        assert!(pairs.contains(&(HintKind::Ipv4, "192.168.1.42:8443")));
        assert!(!hints.iter().any(|h| h.text.contains("999.1.2.3")));
        assert!(pairs.contains(&(HintKind::Ipv6, "[fe80::1]:443")));
        assert!(pairs.contains(&(HintKind::Ipv6, "2001:db8::1")));
        assert!(pairs.contains(&(HintKind::Uuid, "11111111-1111-4111-8111-111111111111")));
        assert!(pairs.contains(&(HintKind::Custom("ticket".to_owned()), "PROJ-404")));
    }

    #[test]
    fn scans_osc8_hyperlinks_with_strict_allowlist_and_soft_wrapped_rows() {
        let good_cells = [
            HintCell {
                col: 0,
                width: 1,
                text: "c",
                hyperlink: Some("https://splinterm.dev"),
            },
            HintCell {
                col: 1,
                width: 1,
                text: "l",
                hyperlink: Some("https://splinterm.dev"),
            },
            HintCell {
                col: 2,
                width: 1,
                text: "i",
                hyperlink: Some("https://splinterm.dev"),
            },
            HintCell {
                col: 3,
                width: 1,
                text: " ",
                hyperlink: None,
            },
            HintCell {
                col: 4,
                width: 1,
                text: "x",
                hyperlink: Some("file:///etc/shadow"),
            },
        ];
        // A URL soft-wrapped across row 1 and row 2:
        let wrap_part1: Vec<HintCell<'_>> = "https://ex"
            .chars()
            .enumerate()
            .map(|(col, ch)| HintCell {
                col,
                width: 1,
                text: Box::leak(ch.to_string().into_boxed_str()),
                hyperlink: None,
            })
            .collect();
        let wrap_part2: Vec<HintCell<'_>> = "ample.org/ok"
            .chars()
            .enumerate()
            .map(|(col, ch)| HintCell {
                col,
                width: 1,
                text: Box::leak(ch.to_string().into_boxed_str()),
                hyperlink: None,
            })
            .collect();
        let rows = [
            HintRow {
                row: 0,
                cells: &good_cells,
                wrapped_from_previous: false,
            },
            HintRow {
                row: 1,
                cells: &wrap_part1,
                wrapped_from_previous: false,
            },
            HintRow {
                row: 2,
                cells: &wrap_part2,
                wrapped_from_previous: true,
            },
        ];
        let hints = scan_visible_rows(&rows, &HintScannerConfig::default());
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].kind, HintKind::Osc8Hyperlink);
        assert_eq!(hints[0].text, "https://splinterm.dev");
        assert_eq!(
            hints[0].spans,
            vec![HintSpan {
                row: 0,
                start_col: 0,
                end_col: 3
            }]
        );
        assert_eq!(hints[1].kind, HintKind::Url);
        assert_eq!(hints[1].text, "https://example.org/ok");
        assert_eq!(
            hints[1].spans,
            vec![
                HintSpan {
                    row: 1,
                    start_col: 0,
                    end_col: 10
                },
                HintSpan {
                    row: 2,
                    start_col: 0,
                    end_col: 12
                }
            ]
        );
    }

    #[test]
    fn custom_pattern_validation_enforces_size_and_count_caps() {
        assert!(HintPattern::new("bad name", "abc").is_err());
        assert!(HintPattern::new("empty", "").is_err());
        assert!(HintPattern::new("long", "a".repeat(MAX_CUSTOM_PATTERN_SOURCE_BYTES + 1)).is_err());
        assert!(HintPattern::new("invalid", "[unclosed").is_err());
        // Exceeds 64 KiB NFA size limit:
        assert!(HintPattern::new("huge", "a{1000}{1000}").is_err());

        let mut config = HintScannerConfig::default();
        for index in 0..MAX_CUSTOM_HINT_PATTERNS {
            config
                .add_pattern(HintPattern::new(format!("p{index}"), "foo").unwrap())
                .unwrap();
        }
        assert_eq!(
            config.add_pattern(HintPattern::new("overflow", "bar").unwrap()),
            Err(HintConfigError::TooManyPatterns {
                max: MAX_CUSTOM_HINT_PATTERNS
            })
        );
    }

    #[test]
    fn prefix_matching_distinguishes_exact_prefix_and_no_match() {
        let lines = [
            "https://a.example https://b.example https://c.example https://d.example https://e.example",
        ];
        let config = HintScannerConfig::default().with_alphabet("asdf").unwrap();
        let hints = scan_plain_lines(&lines, &config);
        assert_eq!(hints.len(), 5);
        // Labels for 5 items with "asdf": a, s, d, fa, fs
        assert_eq!(match_hint_prefix(&hints, "a"), HintPrefixMatch::Exact(0));
        assert_eq!(
            match_hint_prefix(&hints, "f"),
            HintPrefixMatch::Prefix { remaining: 2 }
        );
        assert_eq!(match_hint_prefix(&hints, "fa"), HintPrefixMatch::Exact(3));
        assert_eq!(match_hint_prefix(&hints, "z"), HintPrefixMatch::NoMatch);
    }
}
