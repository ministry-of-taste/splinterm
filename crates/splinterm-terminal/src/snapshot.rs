//! Borrowed semantic terminal snapshots.
//!
//! Snapshots are in-process read models. They deliberately exclude renderer
//! bookkeeping, wire encodings, and collection ownership choices.

use crate::{
    ActiveScreen, Attributes, Cell, CellContent, Color, ComposedTable, Coordinate, Cursor,
    Hyperlink, HyperlinkId, ImageContentMetadata, ImagePlacement, ProgressReport, Row,
    ScrollRegion, SemanticPromptMark, SemanticPromptState, TerminalModes, TerminalRevision,
    UnderlineStyle, WorkingDirectory, hyperlink::HyperlinkTable,
};

/// Maximum compiled NFA/bytecode size for a regex scrollback search (256 KiB).
pub const MAX_SEARCH_REGEX_SIZE_BYTES: usize = 256 * 1024;

/// Maximum UTF-8 byte length of a scrollback search query.
pub const MAX_SEARCH_QUERY_BYTES: usize = 256;

/// Maximum results returned in one scrollback search page.
pub const MAX_SEARCH_RESULTS: usize = 64;

/// Maximum UTF-8 byte length of a search match preview.
pub const MAX_SEARCH_PREVIEW_BYTES: usize = 256;

/// How a scrollback search interprets its query string.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum SearchMode {
    /// Literal substring matching.
    #[default]
    Literal,
    /// Linear-time regular expression matching bounded by [`MAX_SEARCH_REGEX_SIZE_BYTES`].
    Regex,
}

/// Validation or compilation error for a bounded scrollback search.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SearchError {
    /// The query string is empty.
    #[error("search query must not be empty")]
    EmptyQuery,
    /// The query string exceeds [`MAX_SEARCH_QUERY_BYTES`].
    #[error("search query exceeds {MAX_SEARCH_QUERY_BYTES} bytes")]
    QueryTooLong,
    /// The regular expression is malformed or exceeds [`MAX_SEARCH_REGEX_SIZE_BYTES`].
    #[error("invalid regular expression: {0}")]
    InvalidRegex(String),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SnapshotRequest {
    pub max_scrollback_rows: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Dimensions {
    pub columns: usize,
    pub rows: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CursorSnapshot {
    pub cursor: Cursor,
    pub viewport_position: Option<Coordinate>,
}

#[derive(Debug)]
pub struct ScrollbackPage<'a> {
    pub history_generation: u64,
    pub terminal_revision: TerminalRevision,
    pub rows: Vec<RowSnapshot<'a>>,
    pub has_older: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchMatch {
    pub row_id: u64,
    pub start_column: usize,
    pub end_column: usize,
    pub preview: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchPage {
    pub history_generation: u64,
    pub terminal_revision: TerminalRevision,
    pub matches: Vec<SearchMatch>,
    pub has_older: bool,
    /// Rows to skip from the newest to continue; it moves when rows append.
    pub next_offset: Option<usize>,
    /// Continue with the history rows older than this one. History row ids
    /// are stable within a history generation, so this stays right while
    /// output appends.
    pub next_before_row_id: Option<u64>,
    /// The page holds a screen row's match or continues by offset. Both
    /// are right only at `terminal_revision`: a screen row takes a new id
    /// when it scrolls into history, and an offset moves when rows append.
    pub revision_bound: bool,
    pub timed_out: bool,
}

/// Where a search page starts, newest-first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchFrom {
    /// After skipping this many of the newest rows.
    Offset(usize),
    /// At the newest history row older than this history row id.
    BeforeRow(u64),
}

impl From<usize> for SearchFrom {
    fn from(offset: usize) -> Self {
        Self::Offset(offset)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrollbackSnapshot {
    pub history_generation: u64,
    pub oldest_available_row_id: Option<u64>,
    pub newest_available_row_id: Option<u64>,
    pub available_rows: usize,
    pub returned_rows: usize,
    pub omitted_oldest_rows: usize,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "snapshot fields directly represent independent SGR rendition flags"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellAttributesSnapshot {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: UnderlineStyle,
    pub underline_color: Color,
    pub strikethrough: bool,
    pub blink: bool,
    pub conceal: bool,
    pub reverse: bool,
    pub foreground: Color,
    pub background: Color,
}

impl From<Attributes> for CellAttributesSnapshot {
    fn from(attributes: Attributes) -> Self {
        Self {
            bold: attributes.bold(),
            dim: attributes.dim(),
            italic: attributes.italic(),
            underline: attributes.underline_style(),
            underline_color: attributes.underline_color(),
            strikethrough: attributes.strikethrough(),
            blink: attributes.blink(),
            conceal: attributes.conceal(),
            reverse: attributes.reverse(),
            foreground: attributes.foreground(),
            background: attributes.background(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellSnapshotContent<'a> {
    Empty,
    Scalar(char),
    Composed(&'a [char]),
    Spacer { remaining: u32 },
}

#[derive(Clone, Copy, Debug)]
pub struct CellSnapshot<'a> {
    cell: &'a Cell,
    composed: &'a ComposedTable,
    hyperlinks: &'a HyperlinkTable,
}

impl<'a> CellSnapshot<'a> {
    #[must_use]
    pub fn content(self) -> CellSnapshotContent<'a> {
        match self.cell.content() {
            CellContent::Empty => CellSnapshotContent::Empty,
            CellContent::Scalar(character) => CellSnapshotContent::Scalar(character),
            CellContent::Composed(key) => self
                .composed
                .chars(key)
                .map_or(CellSnapshotContent::Empty, CellSnapshotContent::Composed),
            CellContent::Spacer(remaining) => CellSnapshotContent::Spacer { remaining },
        }
    }

    #[must_use]
    pub fn attributes(self) -> CellAttributesSnapshot {
        self.cell.attributes().into()
    }

    /// Returns the live OSC 8 hyperlink identifier on this cell, if still retained.
    #[must_use]
    pub fn hyperlink_id(self) -> Option<HyperlinkId> {
        self.cell
            .hyperlink()
            .filter(|id| self.hyperlinks.contains(*id))
    }

    /// Resolves the OSC 8 hyperlink attached to this cell, if any.
    #[must_use]
    pub fn hyperlink(self) -> Option<&'a Hyperlink> {
        self.cell.hyperlink().and_then(|id| self.hyperlinks.get(id))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RowSnapshot<'a> {
    id: Option<u64>,
    row: &'a Row,
    composed: &'a ComposedTable,
    hyperlinks: &'a HyperlinkTable,
}

impl<'a> RowSnapshot<'a> {
    pub(crate) const fn visible(
        id: u64,
        row: &'a Row,
        composed: &'a ComposedTable,
        hyperlinks: &'a HyperlinkTable,
    ) -> Self {
        Self {
            id: Some(id),
            row,
            composed,
            hyperlinks,
        }
    }

    pub(crate) const fn scrollback(
        id: u64,
        row: &'a Row,
        composed: &'a ComposedTable,
        hyperlinks: &'a HyperlinkTable,
    ) -> Self {
        Self {
            id: Some(id),
            row,
            composed,
            hyperlinks,
        }
    }

    #[must_use]
    pub const fn id(self) -> Option<u64> {
        self.id
    }

    #[must_use]
    pub const fn linebreak(self) -> bool {
        self.row.has_linebreak()
    }

    #[must_use]
    pub const fn semantic_prompt(self) -> Option<SemanticPromptMark> {
        self.row.semantic_prompt()
    }

    #[must_use]
    pub fn cells(self) -> impl ExactSizeIterator<Item = CellSnapshot<'a>> {
        self.row.cells().iter().map(|cell| CellSnapshot {
            cell,
            composed: self.composed,
            hyperlinks: self.hyperlinks,
        })
    }
}

#[derive(Debug)]
pub struct TerminalSnapshot<'a> {
    revision: TerminalRevision,
    dimensions: Dimensions,
    active_screen: ActiveScreen,
    cursor: CursorSnapshot,
    modes: TerminalModes,
    scroll_region: ScrollRegion,
    view_follows_live: bool,
    title: &'a str,
    cwd: Option<&'a WorkingDirectory>,
    progress: ProgressReport,
    semantic_prompt: SemanticPromptState,
    hyperlinks: &'a HyperlinkTable,
    palette: &'a [u32; 256],
    default_colors: &'a [u32; 3],
    image_contents: Vec<ImageContentMetadata>,
    image_placements: Vec<ImagePlacement>,
    visible_rows: Vec<RowSnapshot<'a>>,
    scrollback_rows: Vec<RowSnapshot<'a>>,
    scrollback: ScrollbackSnapshot,
}

impl<'a> TerminalSnapshot<'a> {
    #[allow(
        clippy::too_many_arguments,
        reason = "snapshot construction mirrors its semantic fields"
    )]
    pub(crate) fn new(
        revision: TerminalRevision,
        dimensions: Dimensions,
        active_screen: ActiveScreen,
        cursor: CursorSnapshot,
        modes: TerminalModes,
        scroll_region: ScrollRegion,
        view_follows_live: bool,
        title: &'a str,
        cwd: Option<&'a WorkingDirectory>,
        progress: ProgressReport,
        semantic_prompt: SemanticPromptState,
        hyperlinks: &'a HyperlinkTable,
        palette: &'a [u32; 256],
        default_colors: &'a [u32; 3],
        image_contents: Vec<ImageContentMetadata>,
        image_placements: Vec<ImagePlacement>,
        visible_rows: Vec<RowSnapshot<'a>>,
        scrollback_rows: Vec<RowSnapshot<'a>>,
        scrollback: ScrollbackSnapshot,
    ) -> Self {
        Self {
            revision,
            dimensions,
            active_screen,
            cursor,
            modes,
            scroll_region,
            view_follows_live,
            title,
            cwd,
            progress,
            semantic_prompt,
            hyperlinks,
            palette,
            default_colors,
            image_contents,
            image_placements,
            visible_rows,
            scrollback_rows,
            scrollback,
        }
    }

    #[must_use]
    pub const fn revision(&self) -> TerminalRevision {
        self.revision
    }
    #[must_use]
    pub const fn dimensions(&self) -> Dimensions {
        self.dimensions
    }
    #[must_use]
    pub const fn active_screen(&self) -> ActiveScreen {
        self.active_screen
    }
    #[must_use]
    pub const fn cursor(&self) -> CursorSnapshot {
        self.cursor
    }
    #[must_use]
    pub const fn modes(&self) -> TerminalModes {
        self.modes
    }
    #[must_use]
    pub const fn scroll_region(&self) -> ScrollRegion {
        self.scroll_region
    }
    #[must_use]
    pub const fn view_follows_live(&self) -> bool {
        self.view_follows_live
    }
    #[must_use]
    pub const fn title(&self) -> &'a str {
        self.title
    }
    #[must_use]
    pub const fn cwd(&self) -> Option<&'a WorkingDirectory> {
        self.cwd
    }
    #[must_use]
    pub const fn progress(&self) -> ProgressReport {
        self.progress
    }
    #[must_use]
    pub const fn semantic_prompt(&self) -> SemanticPromptState {
        self.semantic_prompt
    }
    #[must_use]
    pub fn hyperlink(&self, id: HyperlinkId) -> Option<&'a Hyperlink> {
        self.hyperlinks.get(id)
    }
    #[must_use]
    pub fn hyperlink_count(&self) -> usize {
        self.hyperlinks.len()
    }
    #[must_use]
    pub const fn palette(&self) -> &'a [u32; 256] {
        self.palette
    }
    #[must_use]
    pub const fn default_colors(&self) -> &'a [u32; 3] {
        self.default_colors
    }
    #[must_use]
    pub fn image_contents(&self) -> impl ExactSizeIterator<Item = ImageContentMetadata> + '_ {
        self.image_contents.iter().copied()
    }
    #[must_use]
    pub fn image_placements(&self) -> impl ExactSizeIterator<Item = ImagePlacement> + '_ {
        self.image_placements.iter().copied()
    }
    #[must_use]
    pub fn visible_rows(&self) -> impl ExactSizeIterator<Item = RowSnapshot<'a>> + '_ {
        self.visible_rows.iter().copied()
    }
    #[must_use]
    pub fn scrollback_rows(&self) -> impl ExactSizeIterator<Item = RowSnapshot<'a>> + '_ {
        self.scrollback_rows.iter().copied()
    }
    #[must_use]
    pub const fn scrollback(&self) -> ScrollbackSnapshot {
        self.scrollback
    }
}
