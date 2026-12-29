//! Pure declarative tab and status bar template parser and renderer.
//!
//! Templates use a closed, non-executable token set (`{index}`, `{dojo}`,
//! `{lair}`, `{title}`, `{cwd}`, `{cwd_short}`, `{app}`, `{panes}`, `{zoom}`,
//! `{sync}`, `{agent}`, `{remote}`, `{progress}`, `{mode}`, `{host}`), bounded
//! conditional blocks (`{?flag}...{/flag}`), and bounded width truncation
//! (`{token:width}`). All untrusted context values are stripped of C0/C1 and
//! bidirectional override controls before rendering.

use std::{fmt, sync::Arc};

use unicode_width::UnicodeWidthChar;

/// Maximum template source length in UTF-8 bytes.
pub const MAX_TEMPLATE_BYTES: usize = 256;

/// Maximum number of token references and conditional blocks in one template.
pub const MAX_TEMPLATE_TOKENS: usize = 32;

/// Maximum nesting depth of `{?flag}...{/flag}` conditional blocks.
pub const MAX_TEMPLATE_DEPTH: usize = 4;

/// Maximum display-cell width permitted in a `{token:width}` specifier.
pub const MAX_TOKEN_WIDTH: usize = 256;

/// Maximum UTF-8 bytes produced by a single [`ChromeTemplate::render`] call.
pub const MAX_RENDERED_BYTES: usize = 1024;

/// Default tab-label template.
pub const DEFAULT_TAB_TEMPLATE: &str = "{index}: {dojo}";

/// Default left-aligned status bar template.
pub const DEFAULT_STATUS_LEFT_TEMPLATE: &str = "{?remote}[{remote}] {/remote}{lair} / {dojo}";

/// Default right-aligned status bar template.
pub const DEFAULT_STATUS_RIGHT_TEMPLATE: &str = "{?sync}SYNC {/sync}{?zoom}ZOOM {/zoom}{?mode}{mode} {/mode}{?progress}{progress} {/progress}{cwd_short}";

/// Closed set of non-executable template tokens.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum TemplateToken {
    Index,
    Dojo,
    Lair,
    Title,
    Cwd,
    CwdShort,
    App,
    Panes,
    Zoom,
    Sync,
    Agent,
    Remote,
    Progress,
    Mode,
    Host,
}

impl TemplateToken {
    /// Every supported token in canonical order.
    pub const ALL: [Self; 15] = [
        Self::Index,
        Self::Dojo,
        Self::Lair,
        Self::Title,
        Self::Cwd,
        Self::CwdShort,
        Self::App,
        Self::Panes,
        Self::Zoom,
        Self::Sync,
        Self::Agent,
        Self::Remote,
        Self::Progress,
        Self::Mode,
        Self::Host,
    ];

    /// Parses a token identifier name (case-sensitive ASCII lowercase).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "index" => Some(Self::Index),
            "dojo" => Some(Self::Dojo),
            "lair" => Some(Self::Lair),
            "title" => Some(Self::Title),
            "cwd" => Some(Self::Cwd),
            "cwd_short" => Some(Self::CwdShort),
            "app" => Some(Self::App),
            "panes" => Some(Self::Panes),
            "zoom" => Some(Self::Zoom),
            "sync" => Some(Self::Sync),
            "agent" => Some(Self::Agent),
            "remote" => Some(Self::Remote),
            "progress" => Some(Self::Progress),
            "mode" => Some(Self::Mode),
            "host" => Some(Self::Host),
            _ => None,
        }
    }

    /// Canonical token name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::Dojo => "dojo",
            Self::Lair => "lair",
            Self::Title => "title",
            Self::Cwd => "cwd",
            Self::CwdShort => "cwd_short",
            Self::App => "app",
            Self::Panes => "panes",
            Self::Zoom => "zoom",
            Self::Sync => "sync",
            Self::Agent => "agent",
            Self::Remote => "remote",
            Self::Progress => "progress",
            Self::Mode => "mode",
            Self::Host => "host",
        }
    }
}

/// Errors produced when parsing a declarative [`ChromeTemplate`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TemplateError {
    TooLong {
        bytes: usize,
        max: usize,
    },
    ControlCharacter,
    TooManyTokens {
        max: usize,
    },
    MaxDepthExceeded {
        max: usize,
    },
    UnmatchedOpenBrace,
    UnmatchedCloseBrace,
    EmptyToken,
    UnknownToken(String),
    InvalidWidth(String),
    UnclosedConditional(TemplateToken),
    MismatchedConditional {
        expected: Option<TemplateToken>,
        found: TemplateToken,
    },
}

impl fmt::Display for TemplateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong { bytes, max } => {
                write!(formatter, "template is {bytes} bytes; maximum is {max}")
            }
            Self::ControlCharacter => {
                formatter.write_str("template contains a forbidden control or bidi character")
            }
            Self::TooManyTokens { max } => {
                write!(formatter, "template exceeds maximum of {max} tokens")
            }
            Self::MaxDepthExceeded { max } => {
                write!(
                    formatter,
                    "template conditional nesting exceeds depth {max}"
                )
            }
            Self::UnmatchedOpenBrace => formatter.write_str("unclosed '{' in template"),
            Self::UnmatchedCloseBrace => formatter.write_str("unmatched '}' in template"),
            Self::EmptyToken => formatter.write_str("empty '{}' token in template"),
            Self::UnknownToken(name) => write!(formatter, "unknown template token {name:?}"),
            Self::InvalidWidth(spec) => {
                write!(
                    formatter,
                    "invalid width specifier {spec:?}; expected 1..={MAX_TOKEN_WIDTH}"
                )
            }
            Self::UnclosedConditional(token) => {
                write!(
                    formatter,
                    "unclosed conditional block {{?{}}}",
                    token.as_str()
                )
            }
            Self::MismatchedConditional { expected, found } => match expected {
                Some(expected) => write!(
                    formatter,
                    "mismatched conditional closing tag {{/{}}}; expected {{/{}}}",
                    found.as_str(),
                    expected.as_str()
                ),
                None => write!(
                    formatter,
                    "unexpected conditional closing tag {{/{}}}",
                    found.as_str()
                ),
            },
        }
    }
}

impl std::error::Error for TemplateError {}

/// Render inputs for a single tab or status bar evaluation.
///
/// Every string field is treated as untrusted and sanitized on render.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TemplateContext<'a> {
    /// 1-based tab index (`0` renders empty and evaluates falsy).
    pub index: usize,
    pub dojo: &'a str,
    pub lair: &'a str,
    pub title: &'a str,
    pub cwd: &'a str,
    /// Optional pre-shortened CWD; when `None`, `{cwd_short}` is derived from `cwd`.
    pub cwd_short: Option<&'a str>,
    pub app: &'a str,
    /// Number of panes in the Dojo (`0` renders empty; `{?panes}` is truthy when `> 1`).
    pub panes: usize,
    pub zoom: bool,
    pub sync: bool,
    pub agent: Option<&'a str>,
    pub remote: Option<&'a str>,
    pub progress: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub host: Option<&'a str>,
}

impl TemplateContext<'_> {
    fn is_truthy(&self, token: TemplateToken) -> bool {
        match token {
            TemplateToken::Index => self.index > 0,
            TemplateToken::Dojo => !sanitize_chrome_value(self.dojo).is_empty(),
            TemplateToken::Lair => !sanitize_chrome_value(self.lair).is_empty(),
            TemplateToken::Title => !sanitize_chrome_value(self.title).is_empty(),
            TemplateToken::Cwd => !sanitize_chrome_value(self.cwd).is_empty(),
            TemplateToken::CwdShort => !self.resolved_cwd_short().is_empty(),
            TemplateToken::App => !sanitize_chrome_value(self.app).is_empty(),
            TemplateToken::Panes => self.panes > 1,
            TemplateToken::Zoom => self.zoom,
            TemplateToken::Sync => self.sync,
            TemplateToken::Agent => self
                .agent
                .is_some_and(|value| !sanitize_chrome_value(value).is_empty()),
            TemplateToken::Remote => self
                .remote
                .is_some_and(|value| !sanitize_chrome_value(value).is_empty()),
            TemplateToken::Progress => self
                .progress
                .is_some_and(|value| !sanitize_chrome_value(value).is_empty()),
            TemplateToken::Mode => self
                .mode
                .is_some_and(|value| !sanitize_chrome_value(value).is_empty()),
            TemplateToken::Host => self
                .host
                .is_some_and(|value| !sanitize_chrome_value(value).is_empty()),
        }
    }

    fn resolve(&self, token: TemplateToken) -> String {
        match token {
            TemplateToken::Index => {
                if self.index > 0 {
                    self.index.to_string()
                } else {
                    String::new()
                }
            }
            TemplateToken::Dojo => sanitize_chrome_value(self.dojo),
            TemplateToken::Lair => sanitize_chrome_value(self.lair),
            TemplateToken::Title => sanitize_chrome_value(self.title),
            TemplateToken::Cwd => sanitize_chrome_value(self.cwd),
            TemplateToken::CwdShort => self.resolved_cwd_short(),
            TemplateToken::App => sanitize_chrome_value(self.app),
            TemplateToken::Panes => {
                if self.panes > 0 {
                    self.panes.to_string()
                } else {
                    String::new()
                }
            }
            TemplateToken::Zoom => {
                if self.zoom {
                    "ZOOM".to_owned()
                } else {
                    String::new()
                }
            }
            TemplateToken::Sync => {
                if self.sync {
                    "SYNC".to_owned()
                } else {
                    String::new()
                }
            }
            TemplateToken::Agent => self.agent.map(sanitize_chrome_value).unwrap_or_default(),
            TemplateToken::Remote => self.remote.map(sanitize_chrome_value).unwrap_or_default(),
            TemplateToken::Progress => self.progress.map(sanitize_chrome_value).unwrap_or_default(),
            TemplateToken::Mode => self.mode.map(sanitize_chrome_value).unwrap_or_default(),
            TemplateToken::Host => self.host.map(sanitize_chrome_value).unwrap_or_default(),
        }
    }

    fn resolved_cwd_short(&self) -> String {
        if let Some(explicit) = self.cwd_short {
            return sanitize_chrome_value(explicit);
        }
        let sanitized = sanitize_chrome_value(self.cwd);
        shorten_cwd(&sanitized)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum TemplateNode {
    Literal(String),
    Token {
        token: TemplateToken,
        max_width: Option<usize>,
    },
    Conditional {
        flag: TemplateToken,
        body: Vec<Self>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ChromeTemplateInner {
    raw: String,
    nodes: Vec<TemplateNode>,
    token_count: usize,
}

/// Validated, immutable declarative chrome template.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChromeTemplate {
    inner: Arc<ChromeTemplateInner>,
}

impl ChromeTemplate {
    /// Parses and validates a declarative template string.
    ///
    /// Supported syntax:
    /// - `{token}` or `{token:width}` for any [`TemplateToken`] (`width` in `1..=256`).
    /// - `{?flag}...{/flag}` conditional blocks (nested up to depth 4).
    /// - `{{` and `}}` escape literal braces.
    ///
    /// # Errors
    ///
    /// Returns [`TemplateError`] when the template exceeds size/token/depth
    /// limits, contains control characters, names an unknown token, has an
    /// invalid width, or has unbalanced braces/conditionals.
    pub fn parse(source: &str) -> Result<Self, TemplateError> {
        if source.len() > MAX_TEMPLATE_BYTES {
            return Err(TemplateError::TooLong {
                bytes: source.len(),
                max: MAX_TEMPLATE_BYTES,
            });
        }
        if source.chars().any(is_forbidden_chrome_char) {
            return Err(TemplateError::ControlCharacter);
        }

        let mut token_count = 0usize;
        let mut stack: Vec<(Option<TemplateToken>, Vec<TemplateNode>)> = vec![(None, Vec::new())];
        let mut literal = String::new();
        let bytes = source.as_bytes();
        let mut cursor = 0usize;

        while cursor < bytes.len() {
            match bytes[cursor] {
                b'{' => {
                    if bytes.get(cursor + 1) == Some(&b'{') {
                        literal.push('{');
                        cursor += 2;
                        continue;
                    }
                    flush_literal(&mut literal, current_nodes(&mut stack));
                    let Some(rel_end) = source[cursor + 1..].find('}') else {
                        return Err(TemplateError::UnmatchedOpenBrace);
                    };
                    let inner = &source[cursor + 1..cursor + 1 + rel_end];
                    cursor += rel_end + 2;
                    parse_directive(inner, &mut token_count, &mut stack)?;
                }
                b'}' => {
                    if bytes.get(cursor + 1) == Some(&b'}') {
                        literal.push('}');
                        cursor += 2;
                        continue;
                    }
                    return Err(TemplateError::UnmatchedCloseBrace);
                }
                _ => {
                    let Some(ch) = source[cursor..].chars().next() else {
                        break;
                    };
                    literal.push(ch);
                    cursor += ch.len_utf8();
                }
            }
        }

        flush_literal(&mut literal, current_nodes(&mut stack));
        if stack.len() > 1 {
            if let Some((Some(unclosed), _)) = stack.pop() {
                return Err(TemplateError::UnclosedConditional(unclosed));
            }
            return Err(TemplateError::UnmatchedOpenBrace);
        }

        let nodes = stack.pop().map_or_else(Vec::new, |(_, nodes)| nodes);
        Ok(Self {
            inner: Arc::new(ChromeTemplateInner {
                raw: source.to_owned(),
                nodes,
                token_count,
            }),
        })
    }

    /// Returns the original validated template source string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.inner.raw
    }

    /// Returns the number of tokens and conditional blocks parsed from this template.
    #[must_use]
    pub fn token_count(&self) -> usize {
        self.inner.token_count
    }

    /// Renders this template against `context`, sanitizing all untrusted values
    /// and bounding the final string to [`MAX_RENDERED_BYTES`].
    #[must_use]
    pub fn render(&self, context: &TemplateContext<'_>) -> String {
        let mut output = String::new();
        render_nodes(&self.inner.nodes, context, &mut output);
        output
    }

    /// Renders this template and truncates the result to at most `max_cells`
    /// terminal display cells (appending `…` when truncated and `max_cells > 0`).
    #[must_use]
    pub fn render_bounded(&self, context: &TemplateContext<'_>, max_cells: usize) -> String {
        let rendered = self.render(context);
        truncate_cells(&rendered, max_cells)
    }
}

fn parse_directive(
    inner: &str,
    token_count: &mut usize,
    stack: &mut Vec<(Option<TemplateToken>, Vec<TemplateNode>)>,
) -> Result<(), TemplateError> {
    if inner.is_empty() {
        return Err(TemplateError::EmptyToken);
    }
    if inner.contains('{') {
        return Err(TemplateError::UnmatchedOpenBrace);
    }
    if let Some(flag_name) = inner.strip_prefix('?') {
        let flag = TemplateToken::parse(flag_name)
            .ok_or_else(|| TemplateError::UnknownToken(flag_name.to_owned()))?;
        *token_count += 1;
        if *token_count > MAX_TEMPLATE_TOKENS {
            return Err(TemplateError::TooManyTokens {
                max: MAX_TEMPLATE_TOKENS,
            });
        }
        if stack.len() > MAX_TEMPLATE_DEPTH {
            return Err(TemplateError::MaxDepthExceeded {
                max: MAX_TEMPLATE_DEPTH,
            });
        }
        stack.push((Some(flag), Vec::new()));
    } else if let Some(flag_name) = inner.strip_prefix('/') {
        let found = TemplateToken::parse(flag_name)
            .ok_or_else(|| TemplateError::UnknownToken(flag_name.to_owned()))?;
        let Some((expected, body)) = stack.pop() else {
            return Err(TemplateError::MismatchedConditional {
                expected: None,
                found,
            });
        };
        if expected != Some(found) {
            return Err(TemplateError::MismatchedConditional { expected, found });
        }
        current_nodes(stack).push(TemplateNode::Conditional { flag: found, body });
    } else {
        let (name, max_width) = match inner.split_once(':') {
            Some((name, width_str)) => {
                let width = parse_width(width_str)?;
                (name, Some(width))
            }
            None => (inner, None),
        };
        let token = TemplateToken::parse(name)
            .ok_or_else(|| TemplateError::UnknownToken(name.to_owned()))?;
        *token_count += 1;
        if *token_count > MAX_TEMPLATE_TOKENS {
            return Err(TemplateError::TooManyTokens {
                max: MAX_TEMPLATE_TOKENS,
            });
        }
        current_nodes(stack).push(TemplateNode::Token { token, max_width });
    }
    Ok(())
}

fn current_nodes(
    stack: &mut [(Option<TemplateToken>, Vec<TemplateNode>)],
) -> &mut Vec<TemplateNode> {
    &mut stack
        .last_mut()
        .expect("template parser stack is never empty")
        .1
}

fn flush_literal(literal: &mut String, nodes: &mut Vec<TemplateNode>) {
    if !literal.is_empty() {
        nodes.push(TemplateNode::Literal(std::mem::take(literal)));
    }
}

fn parse_width(spec: &str) -> Result<usize, TemplateError> {
    if spec.is_empty() || !spec.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TemplateError::InvalidWidth(spec.to_owned()));
    }
    let width = spec
        .parse::<usize>()
        .map_err(|_| TemplateError::InvalidWidth(spec.to_owned()))?;
    if width == 0 || width > MAX_TOKEN_WIDTH {
        return Err(TemplateError::InvalidWidth(spec.to_owned()));
    }
    Ok(width)
}

fn render_nodes(nodes: &[TemplateNode], context: &TemplateContext<'_>, output: &mut String) {
    for node in nodes {
        if output.len() >= MAX_RENDERED_BYTES {
            break;
        }
        match node {
            TemplateNode::Literal(text) => push_bounded(output, text),
            TemplateNode::Token { token, max_width } => {
                let value = context.resolve(*token);
                if let Some(width) = max_width {
                    let truncated = truncate_cells(&value, *width);
                    push_bounded(output, &truncated);
                } else {
                    push_bounded(output, &value);
                }
            }
            TemplateNode::Conditional { flag, body } => {
                if context.is_truthy(*flag) {
                    render_nodes(body, context, output);
                }
            }
        }
    }
}

fn push_bounded(output: &mut String, slice: &str) {
    for ch in slice.chars() {
        if output.len() + ch.len_utf8() > MAX_RENDERED_BYTES {
            break;
        }
        output.push(ch);
    }
}

fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn is_forbidden_chrome_char(character: char) -> bool {
    character.is_control() || is_bidi_control(character)
}

/// Sanitizes an untrusted string for chrome rendering by stripping bidi
/// override controls, replacing C0/C1 control characters with spaces, and
/// collapsing whitespace runs.
#[must_use]
pub fn sanitize_chrome_value(value: &str) -> String {
    let mut cleaned = String::with_capacity(value.len().min(MAX_RENDERED_BYTES));
    let mut pending_space = false;
    for character in value.chars() {
        if is_bidi_control(character) {
            continue;
        }
        if character.is_control() || character.is_whitespace() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if cleaned.len() + 1 > MAX_RENDERED_BYTES {
                break;
            }
            cleaned.push(' ');
            pending_space = false;
        }
        if cleaned.len() + character.len_utf8() > MAX_RENDERED_BYTES {
            break;
        }
        cleaned.push(character);
    }
    cleaned
}

/// Fish-style deterministic directory shortening for `{cwd_short}`.
///
/// Intermediate components are shortened to their first scalar (or two scalars
/// for dot-prefixed hidden directories), while preserving `/` or `~` prefixes
/// and the final path component intact.
#[must_use]
pub fn shorten_cwd(path: &str) -> String {
    if path.is_empty() || path == "/" || path == "~" {
        return path.to_owned();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_owned();
    }
    let (prefix, rest) = if let Some(after) = trimmed.strip_prefix("~/") {
        ("~/", after)
    } else if let Some(after) = trimmed.strip_prefix('/') {
        ("/", after)
    } else {
        ("", trimmed)
    };
    let parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return if prefix.is_empty() {
            String::new()
        } else {
            prefix.trim_end_matches('/').to_owned()
        };
    }
    let mut result = String::from(prefix);
    let last_index = parts.len() - 1;
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            result.push('/');
        }
        if index == last_index {
            result.push_str(part);
        } else if let Some(after_dot) = part.strip_prefix('.') {
            result.push('.');
            if let Some(ch) = after_dot.chars().next() {
                result.push(ch);
            }
        } else if let Some(ch) = part.chars().next() {
            result.push(ch);
        }
    }
    result
}

/// Truncates `value` to fit within `max_cells` terminal display cells,
/// appending `…` when characters are omitted.
#[must_use]
pub fn truncate_cells(value: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    let total_width: usize = value
        .chars()
        .map(|ch| UnicodeWidthChar::width(ch).unwrap_or(0).min(2))
        .sum();
    if total_width <= max_cells {
        return value.to_owned();
    }
    if max_cells == 1 {
        return "…".to_owned();
    }
    let limit = max_cells - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let width = UnicodeWidthChar::width(ch).unwrap_or(0).min(2);
        if used + width > limit {
            break;
        }
        used += width;
        out.push(ch);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_all_tokens_and_conditionals() {
        let template = ChromeTemplate::parse(
            "{index}:{lair}/{dojo}|{title}|{cwd}|{cwd_short}|{app}|{panes}|{zoom}|{sync}|{agent}|{remote}|{progress}|{mode}|{host}",
        )
        .unwrap();
        let context = TemplateContext {
            index: 2,
            dojo: "dev",
            lair: "work",
            title: "editor",
            cwd: "/home/alice/projects/splinterm",
            cwd_short: None,
            app: "nvim",
            panes: 3,
            zoom: true,
            sync: true,
            agent: Some("codex"),
            remote: Some("wintermute"),
            progress: Some("42%"),
            mode: Some("COPY"),
            host: Some("vm-1"),
        };
        assert_eq!(
            template.render(&context),
            "2:work/dev|editor|/home/alice/projects/splinterm|/h/a/p/splinterm|nvim|3|ZOOM|SYNC|codex|wintermute|42%|COPY|vm-1"
        );
    }

    #[test]
    fn conditional_blocks_include_or_omit_cleanly_including_nested() {
        let template = ChromeTemplate::parse(
            "{?remote}[{remote}{?host}@{host}{/host}] {/remote}{dojo}{?panes} ({panes}){/panes}{?zoom} [Z]{/zoom}{?sync} [S]{/sync}",
        )
        .unwrap();
        let local_single = TemplateContext {
            dojo: "shell",
            panes: 1,
            ..TemplateContext::default()
        };
        assert_eq!(template.render(&local_single), "shell");

        let remote_multi = TemplateContext {
            dojo: "build",
            panes: 4,
            zoom: true,
            sync: false,
            remote: Some("prod"),
            host: Some("node01"),
            ..TemplateContext::default()
        };
        assert_eq!(
            template.render(&remote_multi),
            "[prod@node01] build (4) [Z]"
        );
    }

    #[test]
    fn width_specifier_and_bounded_render_truncate_by_cells() {
        let template = ChromeTemplate::parse("{index}: {title:8}").unwrap();
        let context = TemplateContext {
            index: 1,
            title: "very-long-terminal-title",
            ..TemplateContext::default()
        };
        assert_eq!(template.render(&context), "1: very-lo…");
        assert_eq!(template.render_bounded(&context, 5), "1: v…");
        assert_eq!(template.render_bounded(&context, 1), "…");
        assert_eq!(template.render_bounded(&context, 0), "");
    }

    #[test]
    fn untrusted_values_are_sanitized_against_control_and_bidi_injection() {
        let template = ChromeTemplate::parse("{title} | {host}").unwrap();
        let context = TemplateContext {
            title: "\x1b[31mevil\u{202e}title\n\tline2\x07",
            host: Some("\u{2066}bad\r\nhost\u{2069}"),
            ..TemplateContext::default()
        };
        assert_eq!(template.render(&context), "[31meviltitle line2 | bad host");
    }

    #[test]
    fn escaped_braces_render_literally() {
        let template = ChromeTemplate::parse("{{{dojo}}}").unwrap();
        let context = TemplateContext {
            dojo: "main",
            ..TemplateContext::default()
        };
        assert_eq!(template.render(&context), "{main}");
    }

    #[test]
    fn parser_rejects_oversized_unknown_unbalanced_and_control_templates() {
        assert_eq!(
            ChromeTemplate::parse(&"a".repeat(MAX_TEMPLATE_BYTES + 1)),
            Err(TemplateError::TooLong {
                bytes: MAX_TEMPLATE_BYTES + 1,
                max: MAX_TEMPLATE_BYTES
            })
        );
        assert_eq!(
            ChromeTemplate::parse("bad\nline"),
            Err(TemplateError::ControlCharacter)
        );
        assert_eq!(
            ChromeTemplate::parse("bad\u{202e}bidi"),
            Err(TemplateError::ControlCharacter)
        );
        assert_eq!(
            ChromeTemplate::parse("{shell_exec}"),
            Err(TemplateError::UnknownToken("shell_exec".to_owned()))
        );
        assert_eq!(
            ChromeTemplate::parse("{dojo:0}"),
            Err(TemplateError::InvalidWidth("0".to_owned()))
        );
        assert_eq!(
            ChromeTemplate::parse("{dojo:999}"),
            Err(TemplateError::InvalidWidth("999".to_owned()))
        );
        assert_eq!(
            ChromeTemplate::parse("{dojo:abc}"),
            Err(TemplateError::InvalidWidth("abc".to_owned()))
        );
        assert_eq!(
            ChromeTemplate::parse("{?zoom}Z"),
            Err(TemplateError::UnclosedConditional(TemplateToken::Zoom))
        );
        assert_eq!(
            ChromeTemplate::parse("{?zoom}Z{/sync}"),
            Err(TemplateError::MismatchedConditional {
                expected: Some(TemplateToken::Zoom),
                found: TemplateToken::Sync
            })
        );
        assert_eq!(
            ChromeTemplate::parse("{/zoom}"),
            Err(TemplateError::MismatchedConditional {
                expected: None,
                found: TemplateToken::Zoom
            })
        );
        assert_eq!(
            ChromeTemplate::parse("{dojo"),
            Err(TemplateError::UnmatchedOpenBrace)
        );
        assert_eq!(
            ChromeTemplate::parse("dojo}"),
            Err(TemplateError::UnmatchedCloseBrace)
        );
        assert_eq!(ChromeTemplate::parse("{}"), Err(TemplateError::EmptyToken));

        let too_many_tokens = "{a}".replace('a', "index").repeat(MAX_TEMPLATE_TOKENS + 1);
        assert_eq!(
            ChromeTemplate::parse(&too_many_tokens),
            Err(TemplateError::TooManyTokens {
                max: MAX_TEMPLATE_TOKENS
            })
        );

        let too_deep =
            "{?zoom}{?sync}{?agent}{?remote}{?mode}x{/mode}{/remote}{/agent}{/sync}{/zoom}";
        assert_eq!(
            ChromeTemplate::parse(too_deep),
            Err(TemplateError::MaxDepthExceeded {
                max: MAX_TEMPLATE_DEPTH
            })
        );
    }

    #[test]
    fn default_templates_parse_and_shorten_cwd_handles_edge_cases() {
        assert!(ChromeTemplate::parse(DEFAULT_TAB_TEMPLATE).is_ok());
        assert!(ChromeTemplate::parse(DEFAULT_STATUS_LEFT_TEMPLATE).is_ok());
        assert!(ChromeTemplate::parse(DEFAULT_STATUS_RIGHT_TEMPLATE).is_ok());

        assert_eq!(shorten_cwd("/"), "/");
        assert_eq!(shorten_cwd("~"), "~");
        assert_eq!(shorten_cwd("~/code/splinterm"), "~/c/splinterm");
        assert_eq!(shorten_cwd("/home/.config/splinterm"), "/h/.c/splinterm");
        assert_eq!(shorten_cwd("relative/sub/leaf"), "r/s/leaf");
    }
}
