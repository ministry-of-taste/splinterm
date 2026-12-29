//! Scale-dependent snapshot frame preparation and incremental row reduction.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use splinterm_automation_client::ImageContentLeaseSet;
use splinterm_protocol::{
    CellAttributes, ColorSource, MAX_COLUMNS, MAX_ROWS, ScrollDirection, TerminalScroll,
    TerminalSnapshot, UnderlineStyle,
};
use swash::{scale::image::Content, shape::ShapeContext};

use crate::{
    box_drawing,
    config::CursorStyle,
    font_shaping::{FeatureSettings, FontLigatures},
    geometry::{CellGeometry, Rect, TerminalPadding, WindowGeometry},
};

use super::{
    BOX_DRAWING_FACE, CachedGlyph, CellMetrics, CursorPresentation, EffectiveCursorShape, FontFace,
    FontGeneration, GlyphBitmapKind, GlyphKey, RenderContext, SNAPSHOT_CJK, SNAPSHOT_EMOJI,
    SNAPSHOT_FALLBACK_START, SNAPSHOT_PRIMARY_BOLD, SNAPSHOT_PRIMARY_BOLD_ITALIC,
    SNAPSHOT_PRIMARY_ITALIC, SNAPSHOT_PRIMARY_REGULAR, cell_metrics, compatibility_render_context,
    cursor::{cursor_colors_for_cell, cursor_draw_rects, cursor_span, effective_cursor_shape},
    decorations::{
        DecorationMetrics, DecorationSpan, ResolvedDecorationDraw, resolve_decoration_span,
    },
    images::{ResolvedImageDraw, SnapshotImage, prepare_snapshot_images, resolve_image_draw},
    raster::{alpha_u8, premultiplied_rgba},
    round_to_i32, snapshot_color_advance, snapshot_glyph, u32_to_f32, with_font_ref,
};

pub(super) const UNINDEXED_GLYPH_SLOT: u32 = u32::MAX;

/// Compact dense glyph table backing a [`SnapshotFrame`].
///
/// Lookups during row preparation use the hash index to deduplicate unique
/// `(face, glyph)` pairs, while hot composition reads directly from `entries`
/// via [`SnapshotGlyph::cache_index`] with zero hashing.
#[derive(Default)]
pub(super) struct GlyphTable {
    entries: Vec<(GlyphKey, Arc<CachedGlyph>)>,
    indices: HashMap<GlyphKey, u32>,
}

impl GlyphTable {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.indices.clear();
    }

    #[cfg(test)]
    pub(super) fn contains_key(&self, key: &GlyphKey) -> bool {
        self.indices.contains_key(key)
    }

    pub(super) fn get(&self, key: &GlyphKey) -> Option<&Arc<CachedGlyph>> {
        let index = *self.indices.get(key)?;
        self.entries
            .get(usize::try_from(index).ok()?)
            .map(|(_, glyph)| glyph)
    }

    pub(super) fn get_index(&self, key: &GlyphKey) -> Option<u32> {
        self.indices.get(key).copied()
    }

    pub(super) fn get_by_slot(&self, slot: u32, key: GlyphKey) -> &CachedGlyph {
        if let Ok(index) = usize::try_from(slot)
            && let Some((entry_key, glyph)) = self.entries.get(index)
            && *entry_key == key
        {
            return glyph;
        }
        &self[&key]
    }

    pub(super) fn insert(&mut self, key: GlyphKey, glyph: Arc<CachedGlyph>) -> u32 {
        if let Some(&slot) = self.indices.get(&key)
            && let Ok(index) = usize::try_from(slot)
            && let Some(entry) = self.entries.get_mut(index)
        {
            entry.1 = glyph;
            return slot;
        }
        let slot = u32::try_from(self.entries.len()).expect("frame glyph table fits u32");
        self.entries.push((key, glyph));
        self.indices.insert(key, slot);
        slot
    }

    pub(super) fn get_or_insert_with(
        &mut self,
        key: GlyphKey,
        create: impl FnOnce() -> Result<Arc<CachedGlyph>>,
    ) -> Result<u32> {
        if let Some(&slot) = self.indices.get(&key) {
            return Ok(slot);
        }
        let glyph = create()?;
        Ok(self.insert(key, glyph))
    }

    #[allow(
        dead_code,
        reason = "read-only iterator for Wave 2G/4A GPU atlas upload"
    )]
    pub(super) fn entries(&self) -> &[(GlyphKey, Arc<CachedGlyph>)] {
        &self.entries
    }

    #[cfg(test)]
    pub(super) fn keys(&self) -> impl Iterator<Item = &GlyphKey> {
        self.entries.iter().map(|(key, _)| key)
    }

    pub(super) fn retain_referenced(&mut self, referenced: &HashSet<GlyphKey>) {
        let mut compacted = Vec::with_capacity(referenced.len());
        let mut indices = HashMap::with_capacity(referenced.len());
        for (key, glyph) in self.entries.drain(..) {
            if referenced.contains(&key) {
                let slot = u32::try_from(compacted.len()).expect("compacted glyph table fits u32");
                compacted.push((key, glyph));
                indices.insert(key, slot);
            }
        }
        self.entries = compacted;
        self.indices = indices;
    }
}

impl std::ops::Index<&GlyphKey> for GlyphTable {
    type Output = Arc<CachedGlyph>;

    fn index(&self, key: &GlyphKey) -> &Self::Output {
        let slot = self.indices[key];
        &self.entries[usize::try_from(slot).expect("glyph slot fits usize")].1
    }
}

#[cfg(test)]
impl<const N: usize> From<[(GlyphKey, Arc<CachedGlyph>); N]> for GlyphTable {
    fn from(items: [(GlyphKey, Arc<CachedGlyph>); N]) -> Self {
        let mut table = Self::new();
        for (key, glyph) in items {
            table.insert(key, glyph);
        }
        table
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SnapshotGlyph {
    pub(super) key: GlyphKey,
    pub(super) cache_index: u32,
    /// Source grid column, not the left edge of ink or contextual dependencies.
    pub(super) column: u32,
    pub(super) row: u32,
    /// Authoritative source span; never used to infer contextual ink bounds.
    pub(super) cells: u32,
    pub(super) cluster_advance: f32,
    pub(super) x_offset: f32,
    pub(super) y_offset: f32,
    pub(super) foreground: [u8; 3],
}

impl PartialEq for SnapshotGlyph {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
            && self.column == other.column
            && self.row == other.row
            && self.cells == other.cells
            && self.cluster_advance == other.cluster_advance
            && self.x_offset == other.x_offset
            && self.y_offset == other.y_offset
            && self.foreground == other.foreground
    }
}

#[allow(dead_code, reason = "read-only accessors for Wave 2G/4A GPU backend")]
impl SnapshotGlyph {
    #[must_use]
    pub(crate) const fn key(self) -> GlyphKey {
        self.key
    }

    #[must_use]
    pub(crate) const fn cache_index(self) -> u32 {
        self.cache_index
    }

    #[must_use]
    pub(crate) const fn column(self) -> u32 {
        self.column
    }

    #[must_use]
    pub(crate) const fn row(self) -> u32 {
        self.row
    }

    #[must_use]
    pub(crate) const fn cells(self) -> u32 {
        self.cells
    }

    #[must_use]
    pub(crate) const fn cluster_advance(self) -> f32 {
        self.cluster_advance
    }

    #[must_use]
    pub(crate) const fn x_offset(self) -> f32 {
        self.x_offset
    }

    #[must_use]
    pub(crate) const fn y_offset(self) -> f32 {
        self.y_offset
    }

    #[must_use]
    pub(crate) const fn foreground(self) -> [u8; 3] {
        self.foreground
    }

    #[must_use]
    pub(crate) const fn is_box_drawing(self) -> bool {
        self.key.face == BOX_DRAWING_FACE
    }
}

/// One coalesced horizontal run of non-default opaque cell backgrounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BackgroundSpan {
    pub(crate) row: u32,
    pub(crate) start_column: u32,
    pub(crate) columns: u32,
    pub(crate) color: [u8; 3],
}

/// Resolved draw command for one placed glyph, shared between CPU SHM and GPU backends.
#[allow(
    dead_code,
    reason = "read-only render-plan DTO for Wave 2G/4A GPU backend"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResolvedGlyphDraw {
    /// Box-drawing solid block rectangle matching Foot's exact opaque fast path.
    OpaqueBlock {
        rect: (i32, i32, u32, u32),
        color: [u8; 4],
    },
    /// Rasterized monochrome or color glyph bitmap positioned in buffer pixels.
    Bitmap {
        key: GlyphKey,
        cache_index: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        kind: GlyphBitmapKind,
        foreground: [u8; 3],
        clip: (i32, i32, i32, i32),
    },
}

/// Resolved cursor draw geometry and color for one frame.
#[allow(
    dead_code,
    reason = "read-only render-plan DTO for Wave 2G/4A GPU backend"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedCursorDraw {
    pub(crate) column: u32,
    pub(crate) row: u32,
    pub(crate) shape: EffectiveCursorShape,
    pub(crate) color: [u8; 4],
    pub(crate) rects: [Option<(i32, i32, u32, u32)>; 4],
}

/// Immutable front-half render plan consumed by GPU backends without duplicating
/// shaping, rasterization, box-drawing, or Foot layout math.
#[allow(
    dead_code,
    reason = "read-only render-plan DTO for Wave 2G/4A GPU backend"
)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SnapshotRenderPlan {
    pub(crate) font_generation_id: u64,
    pub(crate) scale_120: u16,
    pub(crate) canvas_background: [u8; 4],
    pub(crate) background_spans: Vec<BackgroundSpan>,
    pub(crate) images_tier0: Vec<ResolvedImageDraw>,
    pub(crate) images_tier1: Vec<ResolvedImageDraw>,
    pub(crate) glyphs: Vec<ResolvedGlyphDraw>,
    pub(crate) decorations: Vec<ResolvedDecorationDraw>,
    pub(crate) images_tier2: Vec<ResolvedImageDraw>,
    pub(crate) cursor: Option<ResolvedCursorDraw>,
}

/// One immutable, scale-dependent rendering of an owned daemon snapshot.
pub(crate) struct SnapshotFrame {
    pub(super) font_generation: Arc<FontGeneration>,
    pub(super) font_ligatures: FontLigatures,
    pub(super) font_features: FeatureSettings,
    pub(super) font_size: f32,
    pub(super) glyphs: Vec<SnapshotGlyph>,
    pub(super) decorations: Vec<DecorationSpan>,
    pub(super) cache: GlyphTable,
    pub(super) backgrounds: Vec<[u8; 3]>,
    pub(super) default_backgrounds: Vec<bool>,
    pub(super) foregrounds: Vec<[u8; 3]>,
    pub(super) cell_metrics: Vec<DecorationMetrics>,
    pub(super) primary_metrics: [DecorationMetrics; 4],
    pub(super) cell_spans: Vec<u32>,
    pub(super) columns: u32,
    pub(super) rows: u32,
    pub(super) cell_width: u32,
    pub(super) cell_height: u32,
    pub(super) ascent: u32,
    pub(super) descent: u32,
    pub(super) baseline: i32,
    #[allow(dead_code, reason = "retained as the regular-face evidence baseline")]
    pub(super) underline_position: i32,
    #[allow(dead_code, reason = "retained as the regular-face evidence baseline")]
    pub(super) underline_thickness: u32,
    #[allow(dead_code, reason = "retained as the regular-face evidence baseline")]
    pub(super) strike_position: i32,
    #[allow(dead_code, reason = "retained as the regular-face evidence baseline")]
    pub(super) strike_thickness: u32,
    pub(super) padding: TerminalPadding,
    pub(super) cursor: Option<(u32, u32)>,
    pub(super) canvas_background: [u8; 3],
    pub(super) background_alpha: u16,
    pub(super) cursor_color: [u8; 3],
    pub(super) images: Vec<SnapshotImage>,
    pub(super) scale_120: u16,
}

pub(crate) struct TerminalSizeWithLimitStatus {
    pub size: (u16, u16, u16, u16),
    pub column_capped: bool,
    pub row_capped: bool,
}

impl SnapshotFrame {
    pub(crate) const fn cell_width(&self) -> u32 {
        self.cell_width
    }

    pub(crate) const fn cell_height(&self) -> u32 {
        self.cell_height
    }

    pub(crate) const fn image_count(&self) -> usize {
        self.images.len()
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    pub(crate) const fn scale_120(&self) -> u16 {
        self.scale_120
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn font_generation_id(&self) -> u64 {
        self.font_generation.id
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn font_size(&self) -> f32 {
        self.font_size
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn font_ligatures(&self) -> FontLigatures {
        self.font_ligatures
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn columns(&self) -> u32 {
        self.columns
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn rows(&self) -> u32 {
        self.rows
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn ascent(&self) -> u32 {
        self.ascent
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn descent(&self) -> u32 {
        self.descent
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn baseline(&self) -> i32 {
        self.baseline
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn padding(&self) -> TerminalPadding {
        self.padding
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn canvas_background(&self) -> [u8; 3] {
        self.canvas_background
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn background_alpha(&self) -> u16 {
        self.background_alpha
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn canvas_background_premultiplied_rgba(&self) -> [u8; 4] {
        premultiplied_rgba(self.canvas_background, alpha_u8(self.background_alpha))
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn cursor_position(&self) -> Option<(u32, u32)> {
        self.cursor
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) const fn cursor_color(&self) -> [u8; 3] {
        self.cursor_color
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn backgrounds(&self) -> &[[u8; 3]] {
        &self.backgrounds
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn default_backgrounds(&self) -> &[bool] {
        &self.default_backgrounds
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn foregrounds(&self) -> &[[u8; 3]] {
        &self.foregrounds
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn cell_spans(&self) -> &[u32] {
        &self.cell_spans
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn placed_glyphs(&self) -> &[SnapshotGlyph] {
        &self.glyphs
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn decorations(&self) -> &[DecorationSpan] {
        &self.decorations
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn images(&self) -> &[SnapshotImage] {
        &self.images
    }

    #[allow(dead_code, reason = "read-only accessor for Wave 2G/4A GPU backend")]
    #[must_use]
    pub(crate) fn cached_glyph(&self, key: GlyphKey) -> Option<&CachedGlyph> {
        self.cache.get(&key).map(Arc::as_ref)
    }

    /// Direct compact-table lookup used by the CPU hot loop and GPU atlas uploader.
    #[inline]
    pub(crate) fn glyph_for(&self, placed: &SnapshotGlyph) -> &CachedGlyph {
        self.cache.get_by_slot(placed.cache_index, placed.key)
    }

    /// Iterates every unique rasterized glyph in the frame's dense table with its slot index.
    #[allow(
        dead_code,
        reason = "read-only accessor for Wave 2G/4A GPU atlas upload"
    )]
    pub(crate) fn glyph_table_entries(
        &self,
    ) -> impl Iterator<Item = (u32, GlyphKey, &CachedGlyph)> {
        self.cache
            .entries()
            .iter()
            .enumerate()
            .map(|(slot, (key, glyph))| {
                (
                    u32::try_from(slot).expect("glyph slot fits u32"),
                    *key,
                    glyph.as_ref(),
                )
            })
    }

    /// Emits bit-exact coalesced horizontal runs of non-default opaque cell backgrounds
    /// for all dirty visible rows, preserving Foot's right-to-left wide-cell overwrite order.
    pub(crate) fn for_each_background_span(
        &self,
        visible_columns: u32,
        visible_rows: u32,
        dirty_rows: Option<&[bool]>,
        mut visit: impl FnMut(BackgroundSpan),
    ) {
        let rows = self.rows.min(visible_rows);
        let cols = self.columns.min(visible_columns);
        if rows == 0 || cols == 0 {
            return;
        }
        let frame_cols = usize::try_from(self.columns).expect("frame columns fit usize");
        for row in 0..rows {
            if let Some(dirty) = dirty_rows
                && !dirty
                    .get(usize::try_from(row).expect("row fits usize"))
                    .copied()
                    .unwrap_or(false)
            {
                continue;
            }
            let row_base = usize::try_from(row).expect("row fits usize") * frame_cols;
            let mut active: Option<(u32, u32, [u8; 3])> = None;
            for column in (0..cols).rev() {
                let index = row_base + usize::try_from(column).expect("column fits usize");
                if self.default_backgrounds[index] {
                    if let Some((start, end, color)) = active.take() {
                        visit(BackgroundSpan {
                            row,
                            start_column: start,
                            columns: end - start,
                            color,
                        });
                    }
                    continue;
                }
                let span = self.cell_spans[index].max(1);
                let col_end = column.saturating_add(span);
                let color = self.backgrounds[index];
                match active {
                    Some((run_start, run_end, run_color))
                        if run_color == color && col_end >= run_start =>
                    {
                        active = Some((column, run_end.max(col_end), color));
                    }
                    Some((_, run_end, _)) if col_end >= run_end => {
                        active = Some((column, col_end, color));
                    }
                    Some((run_start, run_end, run_color)) => {
                        let clipped_start = run_start.max(col_end);
                        if clipped_start < run_end {
                            visit(BackgroundSpan {
                                row,
                                start_column: clipped_start,
                                columns: run_end - clipped_start,
                                color: run_color,
                            });
                        }
                        active = Some((column, col_end, color));
                    }
                    None => {
                        active = Some((column, col_end, color));
                    }
                }
            }
            if let Some((start, end, color)) = active {
                visit(BackgroundSpan {
                    row,
                    start_column: start,
                    columns: end - start,
                    color,
                });
            }
        }
    }

    #[allow(
        dead_code,
        reason = "read-only render-plan helper for Wave 2G/4A GPU backend"
    )]
    #[must_use]
    pub(crate) fn background_spans(
        &self,
        geometry: &WindowGeometry,
        dirty_rows: Option<&[bool]>,
    ) -> Vec<BackgroundSpan> {
        let mut spans = Vec::new();
        self.for_each_background_span(geometry.columns, geometry.rows, dirty_rows, |span| {
            spans.push(span);
        });
        spans
    }

    #[allow(
        dead_code,
        reason = "read-only render-plan helper for Wave 2G/4A GPU backend"
    )]
    #[must_use]
    pub(crate) fn resolve_glyph_draw(
        &self,
        geometry: &WindowGeometry,
        placed: &SnapshotGlyph,
        foreground: [u8; 3],
        clip: Option<(i32, i32, i32, i32)>,
    ) -> Option<ResolvedGlyphDraw> {
        let glyph = self.glyph_for(placed);
        let (cell_x, cell_y, _, _) = self.cell_rect(geometry, placed.column, placed.row)?;
        let pen_x = cell_x + round_to_i32(placed.x_offset);
        let baseline = cell_y + self.baseline - round_to_i32(placed.y_offset);
        let grid = geometry.grid_rect;
        let grid_clip = (
            i32::try_from(grid.x).unwrap_or(i32::MAX),
            i32::try_from(grid.y).unwrap_or(i32::MAX),
            i32::try_from(grid.x.saturating_add(grid.width)).unwrap_or(i32::MAX),
            i32::try_from(grid.y.saturating_add(grid.height)).unwrap_or(i32::MAX),
        );
        let clip = clip.map_or(Some(grid_clip), |clip| {
            let intersection = (
                grid_clip.0.max(clip.0),
                grid_clip.1.max(clip.1),
                grid_clip.2.min(clip.2),
                grid_clip.3.min(clip.3),
            );
            (intersection.0 < intersection.2 && intersection.1 < intersection.3)
                .then_some(intersection)
        })?;
        if placed.key.face == BOX_DRAWING_FACE {
            let character = char::from_u32(u32::from(placed.key.glyph));
            if let Some((rect_x, rect_y, rect_width, rect_height)) =
                character.and_then(|character| {
                    box_drawing::opaque_block_rect(character, glyph.width, glyph.height)
                })
            {
                let block_left =
                    pen_x + glyph.left + i32::try_from(rect_x).expect("block x fits i32");
                let block_top =
                    baseline - glyph.top + i32::try_from(rect_y).expect("block y fits i32");
                let left = block_left.max(clip.0);
                let top = block_top.max(clip.1);
                let right = block_left
                    .saturating_add(i32::try_from(rect_width).unwrap_or(i32::MAX))
                    .min(clip.2);
                let bottom = block_top
                    .saturating_add(i32::try_from(rect_height).unwrap_or(i32::MAX))
                    .min(clip.3);
                if left < right && top < bottom {
                    return Some(ResolvedGlyphDraw::OpaqueBlock {
                        rect: (
                            left,
                            top,
                            u32::try_from(right - left).unwrap_or(0),
                            u32::try_from(bottom - top).unwrap_or(0),
                        ),
                        color: [foreground[0], foreground[1], foreground[2], 0xff],
                    });
                }
                return None;
            }
        }
        Some(ResolvedGlyphDraw::Bitmap {
            key: placed.key,
            cache_index: self
                .cache
                .get_index(&placed.key)
                .unwrap_or(placed.cache_index),
            x: pen_x + glyph.left,
            y: baseline - glyph.top,
            width: glyph.width,
            height: glyph.height,
            kind: glyph.bitmap_kind(),
            foreground,
            clip,
        })
    }

    #[allow(
        dead_code,
        reason = "read-only render-plan helper for Wave 2G/4A GPU backend"
    )]
    #[must_use]
    pub(crate) fn resolved_image_draws(
        &self,
        geometry: &WindowGeometry,
        region: Rect,
        tier: u8,
    ) -> Vec<ResolvedImageDraw> {
        self.images
            .iter()
            .enumerate()
            .filter(|(_, image)| image.tier() == tier)
            .filter_map(|(index, image)| resolve_image_draw(self, geometry, region, index, image))
            .collect()
    }

    #[allow(
        dead_code,
        reason = "read-only render-plan helper for Wave 2G/4A GPU backend"
    )]
    #[must_use]
    pub(crate) fn cursor_draw(
        &self,
        geometry: &WindowGeometry,
        cursor_visible: bool,
        cursor_style: CursorStyle,
        presentation: CursorPresentation,
    ) -> Option<ResolvedCursorDraw> {
        let shape = effective_cursor_shape(cursor_style, cursor_visible, presentation);
        if shape == EffectiveCursorShape::None {
            return None;
        }
        let (column, row) = self.cursor?;
        let index = usize::try_from(row.checked_mul(self.columns)?.checked_add(column)?).ok()?;
        let (x, y, _, _) = self.cell_rect(geometry, column, row)?;
        let cursor_color = cursor_colors_for_cell(
            Some(self.cursor_color),
            *self.foregrounds.get(index)?,
            *self.backgrounds.get(index)?,
        )
        .0;
        let rects = cursor_draw_rects(
            self,
            x,
            y,
            cursor_span(self, column, row),
            *self.cell_metrics.get(index)?,
            shape,
        );
        Some(ResolvedCursorDraw {
            column,
            row,
            shape,
            color: [cursor_color[0], cursor_color[1], cursor_color[2], 0xff],
            rects,
        })
    }

    /// Builds a complete front-half render plan matching CPU SHM composition order.
    #[allow(
        dead_code,
        clippy::too_many_arguments,
        reason = "read-only render-plan entrypoint for Wave 2G/4A GPU backend"
    )]
    #[must_use]
    pub(crate) fn render_plan(
        &self,
        geometry: &WindowGeometry,
        region: Rect,
        dirty_rows: Option<&[bool]>,
        cursor_visible: bool,
        cursor_style: CursorStyle,
        presentation: CursorPresentation,
    ) -> SnapshotRenderPlan {
        let row_is_dirty = |row: u32| {
            dirty_rows.is_none_or(|rows| {
                rows.get(usize::try_from(row).expect("row fits usize"))
                    .copied()
                    .unwrap_or(false)
            })
        };
        let background_spans = self.background_spans(geometry, dirty_rows);
        let images_tier0 = self.resolved_image_draws(geometry, region, 0);
        let images_tier1 = self.resolved_image_draws(geometry, region, 1);
        let images_tier2 = self.resolved_image_draws(geometry, region, 2);
        let effective = effective_cursor_shape(cursor_style, cursor_visible, presentation);
        let mut glyphs = Vec::new();
        let mut decorations = Vec::new();
        for row in 0..self.rows {
            if !row_is_dirty(row) {
                continue;
            }
            let glyph_start = self.glyphs.partition_point(|glyph| glyph.row < row);
            let glyph_end = self.glyphs.partition_point(|glyph| glyph.row <= row);
            let row_glyphs = &self.glyphs[glyph_start..glyph_end];
            let decoration_start = self
                .decorations
                .partition_point(|decoration| decoration.row < row);
            let decoration_end = self
                .decorations
                .partition_point(|decoration| decoration.row <= row);
            let row_decorations = &self.decorations[decoration_start..decoration_end];
            let mut g_end = row_glyphs.len();
            let mut d_end = row_decorations.len();
            for column in (0..self.columns).rev() {
                let has_block_cursor =
                    self.cursor == Some((column, row)) && effective == EffectiveCursorShape::Block;
                let mut g_start = g_end;
                while g_start > 0 && row_glyphs[g_start - 1].column == column {
                    g_start -= 1;
                }
                if !has_block_cursor || self.font_ligatures != FontLigatures::Off {
                    for placed in row_glyphs[g_start..g_end].iter().rev() {
                        if let Some(draw) =
                            self.resolve_glyph_draw(geometry, placed, placed.foreground, None)
                        {
                            glyphs.push(draw);
                        }
                    }
                }
                g_end = g_start;

                let mut d_start = d_end;
                while d_start > 0 && row_decorations[d_start - 1].column == column {
                    d_start -= 1;
                }
                if !has_block_cursor {
                    for decoration in &row_decorations[d_start..d_end] {
                        if let Some(draw) =
                            resolve_decoration_span(self, geometry, decoration, None)
                        {
                            decorations.push(draw);
                        }
                    }
                }
                d_end = d_start;
            }
        }
        let cursor = self
            .cursor
            .filter(|(_, row)| row_is_dirty(*row))
            .and_then(|_| self.cursor_draw(geometry, cursor_visible, cursor_style, presentation));
        SnapshotRenderPlan {
            font_generation_id: self.font_generation.id,
            scale_120: self.scale_120,
            canvas_background: self.canvas_background_premultiplied_rgba(),
            background_spans,
            images_tier0,
            images_tier1,
            glyphs,
            decorations,
            images_tier2,
            cursor,
        }
    }

    pub(super) fn cell_geometry(&self) -> Result<CellGeometry> {
        CellGeometry::from_metrics(
            self.cell_width,
            self.cell_height,
            self.ascent,
            self.descent,
            u32::try_from(self.baseline).context("cell baseline is nonnegative")?,
        )
    }

    /// Tight geometry is used only for initial sizing and deterministic captures.
    pub(super) fn tight_geometry(&self) -> Result<WindowGeometry> {
        WindowGeometry::for_grid(
            self.columns,
            self.rows,
            self.cell_geometry()?,
            self.padding,
            u32::from(self.scale_120),
        )
    }

    #[cfg(test)]
    pub(crate) fn window_geometry(
        &self,
        logical_width: u32,
        logical_height: u32,
        scale_120: u32,
    ) -> Result<WindowGeometry> {
        self.window_geometry_with_limits(
            logical_width,
            logical_height,
            scale_120,
            MAX_COLUMNS,
            MAX_ROWS,
        )
    }

    pub(crate) fn window_geometry_with_limits(
        &self,
        logical_width: u32,
        logical_height: u32,
        scale_120: u32,
        maximum_columns: u16,
        maximum_rows: u16,
    ) -> Result<WindowGeometry> {
        WindowGeometry::fit_window(
            logical_width,
            logical_height,
            self.cell_geometry()?,
            self.padding,
            scale_120,
            2,
            u32::from(maximum_columns),
            2,
            u32::from(maximum_rows),
        )
    }

    #[allow(
        clippy::unused_self,
        reason = "cell rectangles are resolved through the frame consumer boundary"
    )]
    pub(super) fn cell_rect(
        &self,
        geometry: &WindowGeometry,
        column: u32,
        row: u32,
    ) -> Option<(i32, i32, u32, u32)> {
        let rect = geometry.cell_rect(column, row)?;
        Some((
            i32::try_from(rect.x).ok()?,
            i32::try_from(rect.y).ok()?,
            rect.width,
            rect.height,
        ))
    }

    pub(crate) fn initial_logical_size(
        &self,
        columns: u16,
        rows: u16,
        scale_120: u32,
    ) -> Result<(u32, u32)> {
        let geometry = WindowGeometry::for_grid(
            u32::from(columns),
            u32::from(rows),
            self.cell_geometry()?,
            self.padding,
            scale_120,
        )?;
        Ok((geometry.logical_width(), geometry.logical_height()))
    }

    pub(crate) fn cell_at(
        &self,
        logical_x: f64,
        logical_y: f64,
        geometry: &WindowGeometry,
    ) -> Option<(usize, usize)> {
        let (row, column) = (geometry.surface_scale_120() == u32::from(self.scale_120))
            .then(|| geometry.cell_at_logical(logical_x, logical_y))??;
        (row < self.rows as usize && column < self.columns as usize).then_some((row, column))
    }

    pub(crate) fn cursor_rectangle(
        &self,
        geometry: &WindowGeometry,
    ) -> Option<(i32, i32, i32, i32)> {
        let (column, row) = self.cursor?;
        if geometry.surface_scale_120() != u32::from(self.scale_120) {
            return None;
        }
        let rect = geometry.logical_cell_rect(column, row)?;
        Some((rect.x, rect.y, rect.width, rect.height))
    }

    #[cfg(test)]
    pub(crate) fn terminal_size(
        &self,
        logical_width: u32,
        logical_height: u32,
        scale_120: u32,
    ) -> Result<(u16, u16, u16, u16)> {
        self.terminal_size_with_limits(
            logical_width,
            logical_height,
            scale_120,
            MAX_COLUMNS,
            MAX_ROWS,
        )
    }

    #[cfg(test)]
    pub(crate) fn terminal_size_with_limits(
        &self,
        logical_width: u32,
        logical_height: u32,
        scale_120: u32,
        maximum_columns: u16,
        maximum_rows: u16,
    ) -> Result<(u16, u16, u16, u16)> {
        self.terminal_size_with_limit_status(
            logical_width,
            logical_height,
            scale_120,
            maximum_columns,
            maximum_rows,
        )
        .map(|status| status.size)
    }

    pub(crate) fn terminal_size_with_limit_status(
        &self,
        logical_width: u32,
        logical_height: u32,
        scale_120: u32,
        maximum_columns: u16,
        maximum_rows: u16,
    ) -> Result<TerminalSizeWithLimitStatus> {
        let geometry = self.window_geometry_with_limits(
            logical_width,
            logical_height,
            scale_120,
            maximum_columns,
            maximum_rows,
        )?;
        let (pixel_width, pixel_height) = geometry.terminal_pixels()?;
        Ok(TerminalSizeWithLimitStatus {
            size: (
                u16::try_from(geometry.columns).context("terminal columns fit u16")?,
                u16::try_from(geometry.rows).context("terminal rows fit u16")?,
                pixel_width,
                pixel_height,
            ),
            column_capped: geometry.column_capped,
            row_capped: geometry.row_capped,
        })
    }

    #[allow(
        clippy::too_many_lines,
        reason = "static snapshot preparation keeps bounded font, shaping, cache, cell-span, and color conversion together"
    )]
    pub(crate) fn load(snapshot: &TerminalSnapshot, integer_scale: u32) -> Result<Self> {
        let scale_120 = integer_scale
            .checked_mul(120)
            .context("integer scale overflow")?;
        Self::load_scaled(snapshot, scale_120)
    }

    pub(crate) fn load_scaled(snapshot: &TerminalSnapshot, scale_120: u32) -> Result<Self> {
        let context = compatibility_render_context()?;
        Self::load_scaled_with_context(snapshot, scale_120, &context)
    }

    pub(crate) fn load_scaled_with_context(
        snapshot: &TerminalSnapshot,
        scale_120: u32,
        context: &RenderContext,
    ) -> Result<Self> {
        Self::load_scaled_with_sources_and_context(snapshot, scale_120, None, context)
    }

    pub(crate) fn load_scaled_with_sources(
        snapshot: &TerminalSnapshot,
        scale_120: u32,
        sources: Option<&ImageContentLeaseSet>,
    ) -> Result<Self> {
        let context = compatibility_render_context()?;
        Self::load_scaled_with_sources_and_context(snapshot, scale_120, sources, &context)
    }

    pub(crate) fn load_scaled_with_sources_and_context(
        snapshot: &TerminalSnapshot,
        scale_120: u32,
        sources: Option<&ImageContentLeaseSet>,
        context: &RenderContext,
    ) -> Result<Self> {
        Self::load_bounded(snapshot, scale_120, sources, context, None)
    }

    /// Loads trusted chrome text: like [`Self::load_scaled_with_context`],
    /// but at the context's chrome font size instead of the zoomed terminal
    /// size, and shrinking that font, never growing it, until a cell is at
    /// most `maximum_cell_height` buffer pixels tall, so chrome stays inside
    /// its fixed rows.
    pub(super) fn load_chrome_with_maximum_cell_height(
        snapshot: &TerminalSnapshot,
        scale_120: u32,
        context: &RenderContext,
        maximum_cell_height: u32,
    ) -> Result<Self> {
        Self::load_bounded(
            snapshot,
            scale_120,
            None,
            context,
            Some(maximum_cell_height),
        )
    }

    /// `chrome_cell_height` is `Some` only for trusted chrome text, which is
    /// drawn at the context's chrome font size within that cell height.
    #[allow(
        clippy::too_many_lines,
        reason = "bounded text and image source preparation share one immutable frame transaction"
    )]
    fn load_bounded(
        snapshot: &TerminalSnapshot,
        scale_120: u32,
        sources: Option<&ImageContentLeaseSet>,
        context: &RenderContext,
        chrome_cell_height: Option<u32>,
    ) -> Result<Self> {
        if snapshot.columns > usize::from(MAX_COLUMNS) || snapshot.rows > usize::from(MAX_ROWS) {
            bail!(
                "snapshot dimensions {}x{} exceed protocol limits {}x{}",
                snapshot.columns,
                snapshot.rows,
                MAX_COLUMNS,
                MAX_ROWS
            );
        }
        if !(120..=960).contains(&scale_120) {
            bail!("scale must be between 1x and 8x");
        }
        let scale_120 = u16::try_from(scale_120).context("scale fits u16")?;
        let font_generation = Arc::clone(context.font_generation()?);
        let faces = &font_generation.faces;
        let (font_size, metrics) = if let Some(maximum) = chrome_cell_height {
            let chrome_size = context.chrome_font_size(u32::from(scale_120))?;
            bounded_cell_metrics(&faces[0], chrome_size, maximum)?
        } else {
            let font_size = context.effective_font_size(u32::from(scale_120))?;
            (font_size, cell_metrics(&faces[0], font_size)?)
        };
        let cell_width = metrics.width;
        let cell_height = metrics.height;
        let baseline = metrics.baseline;
        let columns = u32::try_from(snapshot.columns).context("snapshot columns fit u32")?;
        let rows = u32::try_from(snapshot.rows).context("snapshot rows fit u32")?;
        let background_len = usize::try_from(columns)
            .ok()
            .and_then(|columns| {
                usize::try_from(rows)
                    .ok()
                    .and_then(|rows| columns.checked_mul(rows))
            })
            .context("snapshot background size overflow")?;
        if snapshot.palette.len() != 256 {
            bail!("snapshot palette must contain exactly 256 colors");
        }
        let default_foreground = packed_rgb(snapshot.default_colors[0]);
        let default_background = packed_rgb(snapshot.default_colors[1]);
        let cursor_color = packed_rgb(snapshot.default_colors[2]);
        let default_metrics = DecorationMetrics::from(metrics);
        let mut backgrounds = vec![default_background; background_len];
        let mut default_backgrounds = vec![true; background_len];
        let mut foregrounds = vec![default_foreground; background_len];
        let mut cell_metrics = vec![default_metrics; background_len];
        let mut cell_spans = vec![1; background_len];
        let mut glyphs = Vec::new();
        let mut decorations = Vec::new();
        let mut cache = GlyphTable::new();
        let mut shape_context = ShapeContext::new();
        let primary_metrics = primary_decoration_metrics(faces, font_size)?;

        for row_index in 0..snapshot.rows {
            prepare_snapshot_row(
                snapshot,
                row_index,
                faces,
                scale_120,
                font_size,
                cell_width,
                cell_height,
                baseline,
                default_foreground,
                default_background,
                &primary_metrics,
                context.font_ligatures(),
                context.font_features(),
                &mut shape_context,
                &mut backgrounds,
                &mut default_backgrounds,
                &mut foregrounds,
                &mut cell_metrics,
                &mut cell_spans,
                &mut glyphs,
                &mut decorations,
                &mut cache,
            )?;
        }
        let cursor = snapshot_cursor(snapshot, columns, rows);
        let images = prepare_snapshot_images(snapshot, sources)?;
        let mut frame = Self {
            font_generation,
            font_ligatures: context.font_ligatures(),
            font_features: context.font_features().clone(),
            font_size,
            glyphs,
            decorations,
            cache,
            backgrounds,
            default_backgrounds,
            foregrounds,
            cell_metrics,
            primary_metrics,
            cell_spans,
            columns,
            rows,
            cell_width,
            cell_height,
            ascent: metrics.ascent,
            descent: metrics.descent,
            baseline,
            underline_position: metrics.underline_position,
            underline_thickness: metrics.underline_thickness,
            strike_position: metrics.strike_position,
            strike_thickness: metrics.strike_thickness,
            padding: context.padding(),
            cursor,
            canvas_background: default_background,
            background_alpha: context.background_alpha(),
            cursor_color,
            images,
            scale_120,
        };
        frame.enforce_cache_budget();
        Ok(frame)
    }

    /// Rebuilds only rows whose semantic cell content changed.
    pub(crate) fn refresh_rows(
        &mut self,
        snapshot: &TerminalSnapshot,
        dirty_rows: &[bool],
    ) -> Result<()> {
        let context = compatibility_render_context()?;
        self.refresh_rows_with_context(snapshot, dirty_rows, &context)
    }

    pub(crate) fn refresh_rows_with_context(
        &mut self,
        snapshot: &TerminalSnapshot,
        dirty_rows: &[bool],
        context: &RenderContext,
    ) -> Result<()> {
        if snapshot.columns != self.columns as usize || snapshot.rows != self.rows as usize {
            bail!("incremental frame dimensions changed");
        }
        if snapshot.palette.len() != 256 {
            bail!("snapshot palette must contain exactly 256 colors");
        }
        let context_generation = context.font_generation()?;
        anyhow::ensure!(
            self.font_generation.id == context_generation.id,
            "incremental frame font generation changed; a full rebuild is required"
        );
        anyhow::ensure!(
            self.font_ligatures == context.font_ligatures()
                && self.font_features == *context.font_features(),
            "incremental frame shaping settings changed; a full rebuild is required"
        );
        anyhow::ensure!(
            self.font_size.to_bits()
                == context
                    .effective_font_size(u32::from(self.scale_120))?
                    .to_bits(),
            "incremental frame font size changed; a full rebuild is required"
        );
        self.refresh_prepared_rows(snapshot, dirty_rows)
    }

    fn refresh_prepared_rows(
        &mut self,
        snapshot: &TerminalSnapshot,
        dirty_rows: &[bool],
    ) -> Result<()> {
        anyhow::ensure!(
            snapshot.columns == self.columns as usize
                && snapshot.rows == self.rows as usize
                && snapshot.palette.len() == 256,
            "incremental snapshot geometry or palette is invalid"
        );
        let mut dirty_rows = dirty_rows.to_vec();
        dirty_rows.resize(snapshot.rows, false);
        self.mark_cursor_dirty_rows(snapshot, &mut dirty_rows);
        let faces = &self.font_generation.faces;
        let font_size = self.font_size;
        let default_foreground = packed_rgb(snapshot.default_colors[0]);
        let default_background = packed_rgb(snapshot.default_colors[1]);
        let mut shape_context = ShapeContext::new();
        self.glyphs.retain(|glyph| {
            !usize::try_from(glyph.row)
                .ok()
                .and_then(|row| dirty_rows.get(row))
                .copied()
                .unwrap_or(false)
        });
        self.decorations.retain(|decoration| {
            !usize::try_from(decoration.row)
                .ok()
                .and_then(|row| dirty_rows.get(row))
                .copied()
                .unwrap_or(false)
        });
        for (row_index, dirty) in dirty_rows.iter().copied().enumerate().take(snapshot.rows) {
            if !dirty {
                continue;
            }
            let start = row_index
                .checked_mul(snapshot.columns)
                .context("snapshot row start overflow")?;
            let end = start
                .checked_add(snapshot.columns)
                .context("snapshot row end overflow")?;
            self.backgrounds[start..end].fill(default_background);
            self.default_backgrounds[start..end].fill(true);
            self.foregrounds[start..end].fill(default_foreground);
            prepare_snapshot_row(
                snapshot,
                row_index,
                faces,
                self.scale_120,
                font_size,
                self.cell_width,
                self.cell_height,
                self.baseline,
                default_foreground,
                default_background,
                &self.primary_metrics,
                self.font_ligatures,
                &self.font_features,
                &mut shape_context,
                &mut self.backgrounds,
                &mut self.default_backgrounds,
                &mut self.foregrounds,
                &mut self.cell_metrics,
                &mut self.cell_spans,
                &mut self.glyphs,
                &mut self.decorations,
                &mut self.cache,
            )?;
        }
        self.glyphs.sort_by_key(|glyph| (glyph.row, glyph.column));
        self.decorations.sort_by_key(|span| (span.row, span.column));
        self.enforce_cache_budget();
        self.cursor = snapshot_cursor(snapshot, self.columns, self.rows);
        Ok(())
    }

    pub(crate) fn refresh_images(
        &mut self,
        snapshot: &TerminalSnapshot,
        sources: &ImageContentLeaseSet,
    ) -> Result<()> {
        self.images = prepare_snapshot_images(snapshot, Some(sources))?;
        Ok(())
    }

    /// Shifts prepared viewport rows and rebuilds only rows exposed by local
    /// history navigation. Returns the equivalent pixel scroll operation.
    #[cfg(test)]
    pub(crate) fn scroll_viewport_rows(
        &mut self,
        snapshot: &TerminalSnapshot,
        offset_delta: isize,
    ) -> Result<Option<TerminalScroll>> {
        let context = compatibility_render_context()?;
        self.scroll_viewport_rows_with_context(snapshot, offset_delta, &context)
    }

    pub(crate) fn scroll_viewport_rows_with_context(
        &mut self,
        snapshot: &TerminalSnapshot,
        offset_delta: isize,
        context: &RenderContext,
    ) -> Result<Option<TerminalScroll>> {
        // Pixel scroll-copy cannot erase a cursor-dependent context break moved
        // into a reused row. History transitions involving a visible cursor use
        // the caller's existing full-rebuild path; cursor-free history still copies.
        if self.font_ligatures == FontLigatures::Cursor
            && (self.cursor.is_some()
                || snapshot_cursor(snapshot, self.columns, self.rows).is_some())
        {
            return Ok(None);
        }
        if offset_delta == 0 || self.rows == 0 {
            return Ok(None);
        }
        let count = offset_delta.unsigned_abs().min(self.rows as usize);
        if count == 0 || count >= self.rows as usize {
            return Ok(None);
        }
        let rows = self.rows as usize;
        let columns = self.columns as usize;
        let direction = if offset_delta > 0 {
            let source = 0..(rows - count) * columns;
            let destination = count * columns;
            self.backgrounds.copy_within(source.clone(), destination);
            self.default_backgrounds
                .copy_within(source.clone(), destination);
            self.foregrounds.copy_within(source.clone(), destination);
            self.cell_metrics.copy_within(source.clone(), destination);
            self.cell_spans.copy_within(source, destination);
            self.glyphs.retain_mut(|glyph| {
                glyph.row = glyph
                    .row
                    .saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
                glyph.row < self.rows
            });
            self.decorations.retain_mut(|span| {
                span.row = span
                    .row
                    .saturating_add(u32::try_from(count).unwrap_or(u32::MAX));
                span.row < self.rows
            });
            ScrollDirection::Reverse
        } else {
            let source = count * columns..rows * columns;
            self.backgrounds.copy_within(source.clone(), 0);
            self.default_backgrounds.copy_within(source.clone(), 0);
            self.foregrounds.copy_within(source.clone(), 0);
            self.cell_metrics.copy_within(source.clone(), 0);
            self.cell_spans.copy_within(source, 0);
            self.glyphs.retain_mut(|glyph| {
                let keep = glyph.row >= u32::try_from(count).unwrap_or(u32::MAX);
                if keep {
                    glyph.row -= u32::try_from(count).unwrap_or(0);
                }
                keep
            });
            self.decorations.retain_mut(|span| {
                let keep = span.row >= u32::try_from(count).unwrap_or(u32::MAX);
                if keep {
                    span.row -= u32::try_from(count).unwrap_or(0);
                }
                keep
            });
            ScrollDirection::Forward
        };
        let mut dirty = vec![false; rows];
        let exposed = match direction {
            ScrollDirection::Reverse => 0..count,
            ScrollDirection::Forward => rows - count..rows,
        };
        for row in exposed {
            dirty[row] = true;
        }
        self.refresh_rows_with_context(snapshot, &dirty, context)?;
        Ok(Some(TerminalScroll {
            direction,
            start_row: 0,
            end_row: rows,
            rows: count,
        }))
    }

    fn enforce_cache_budget(&mut self) {
        const MAX_FRAME_GLYPH_CACHE_ENTRIES: usize = 4096;
        if self.cache.len() <= MAX_FRAME_GLYPH_CACHE_ENTRIES {
            return;
        }
        let referenced: HashSet<_> = self.glyphs.iter().map(|glyph| glyph.key).collect();
        self.cache.retain_referenced(&referenced);
        for glyph in &mut self.glyphs {
            glyph.cache_index = self
                .cache
                .get_index(&glyph.key)
                .unwrap_or(UNINDEXED_GLYPH_SLOT);
        }
    }

    /// Marks only old/new reported cursor rows, never blink/focus presentation.
    pub(crate) fn mark_cursor_dirty_rows(&self, snapshot: &TerminalSnapshot, dirty: &mut [bool]) {
        let next = snapshot_cursor(snapshot, self.columns, self.rows);
        if self.font_ligatures != FontLigatures::Cursor || self.cursor == next {
            return;
        }
        for (_, row) in self.cursor.into_iter().chain(next) {
            if let Some(dirty) = dirty.get_mut(row as usize) {
                *dirty = true;
            }
        }
    }

    /// Whether the frame was prepared for a grid of `snapshot`'s size, which
    /// refreshing some of its rows from `snapshot` requires.
    pub(crate) fn shows_grid_of(&self, snapshot: &TerminalSnapshot) -> bool {
        self.columns as usize == snapshot.columns && self.rows as usize == snapshot.rows
    }

    pub(crate) fn can_refresh_cursor_rows(&self, snapshot: &TerminalSnapshot) -> bool {
        self.font_ligatures == FontLigatures::Cursor
            && self.columns as usize == snapshot.columns
            && self.rows as usize == snapshot.rows
    }

    /// Uses the frame's immutable shaping inputs, including for cached panes.
    pub(crate) fn refresh_cursor(&mut self, snapshot: &TerminalSnapshot) -> Result<()> {
        if self.font_ligatures == FontLigatures::Cursor {
            self.refresh_prepared_rows(snapshot, &[])
        } else {
            self.cursor = snapshot_cursor(snapshot, self.columns, self.rows);
            Ok(())
        }
    }
}

pub(super) fn snapshot_cursor(
    snapshot: &TerminalSnapshot,
    columns: u32,
    rows: u32,
) -> Option<(u32, u32)> {
    if !snapshot.input_modes.cursor_visible {
        return None;
    }
    match (
        u32::try_from(snapshot.cursor_column),
        u32::try_from(snapshot.cursor_row),
    ) {
        (Ok(column), Ok(row)) if column < columns && row < rows => Some((column, row)),
        _ => None,
    }
}

/// The smallest pixel size the `FreeType` raster policy accepts.
const MINIMUM_BOUNDED_PIXEL_SIZE: f32 = 6.0;

/// Shrinks `font_size` until the primary face's cell is at most
/// `maximum_cell_height` pixels tall, or the raster floor is reached. A size
/// already within the bound is returned unchanged.
fn bounded_cell_metrics(
    primary_face: &FontFace,
    font_size: f32,
    maximum_cell_height: u32,
) -> Result<(f32, CellMetrics)> {
    let mut size = font_size;
    let mut metrics = cell_metrics(primary_face, size)?;
    // Cell height is close to linear in pixel size, so a proportional step
    // lands at or just above the bound; quarter-pixel steps absorb hinting.
    for _ in 0..16 {
        if metrics.height <= maximum_cell_height || size <= MINIMUM_BOUNDED_PIXEL_SIZE {
            break;
        }
        let proportional = size * u32_to_f32(maximum_cell_height) / u32_to_f32(metrics.height);
        size = proportional
            .min(size - 0.25)
            .max(MINIMUM_BOUNDED_PIXEL_SIZE);
        metrics = cell_metrics(primary_face, size)?;
    }
    Ok((size, metrics))
}

pub(super) fn primary_decoration_metrics(
    faces: &[FontFace],
    font_size: f32,
) -> Result<[DecorationMetrics; 4]> {
    Ok([
        cell_metrics(&faces[SNAPSHOT_PRIMARY_REGULAR], font_size)?.into(),
        cell_metrics(&faces[SNAPSHOT_PRIMARY_BOLD], font_size)?.into(),
        cell_metrics(&faces[SNAPSHOT_PRIMARY_ITALIC], font_size)?.into(),
        cell_metrics(&faces[SNAPSHOT_PRIMARY_BOLD_ITALIC], font_size)?.into(),
    ])
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "row preparation keeps one bounded shaping transaction explicit"
)]
pub(super) fn prepare_snapshot_row(
    snapshot: &TerminalSnapshot,
    row_index: usize,
    faces: &[FontFace],
    scale: u16,
    font_size: f32,
    cell_width: u32,
    cell_height: u32,
    baseline: i32,
    default_foreground: [u8; 3],
    default_background: [u8; 3],
    primary_metrics: &[DecorationMetrics; 4],
    font_ligatures: FontLigatures,
    font_features: &FeatureSettings,
    shape_context: &mut ShapeContext,
    backgrounds: &mut [[u8; 3]],
    default_backgrounds: &mut [bool],
    foregrounds: &mut [[u8; 3]],
    cell_metrics_by_cell: &mut [DecorationMetrics],
    cell_spans: &mut [u32],
    glyphs: &mut Vec<SnapshotGlyph>,
    decorations: &mut Vec<DecorationSpan>,
    cache: &mut GlyphTable,
) -> Result<()> {
    let Some(row) = snapshot.visible_rows.get(row_index) else {
        return Ok(());
    };
    let row_glyph_start = glyphs.len();
    let joined = if font_ligatures == FontLigatures::Off {
        vec![false; snapshot.columns]
    } else {
        prepare_ascii_runs(
            snapshot,
            row_index,
            faces,
            font_size,
            font_ligatures,
            font_features,
            shape_context,
            glyphs,
            cache,
            default_foreground,
            default_background,
        )?
    };
    for (column_index, cell) in row.cells.iter().take(snapshot.columns).enumerate() {
        let (foreground, background) = rendition_colors(
            &cell.attributes,
            &snapshot.palette,
            default_foreground,
            default_background,
        );
        let background_index = row_index
            .checked_mul(snapshot.columns)
            .and_then(|index| index.checked_add(column_index))
            .context("snapshot cell index overflow")?;
        backgrounds[background_index] = background;
        default_backgrounds[background_index] =
            cell.attributes.background_source == ColorSource::Default && !cell.attributes.reverse;
        foregrounds[background_index] = foreground;
        let face_index = primary_face_index(&cell.attributes);
        let metrics = primary_metrics[face_index];
        cell_metrics_by_cell[background_index] = metrics;
        if cell.spacer_remaining.is_some() {
            cell_spans[background_index] = 0;
            continue;
        }
        let cells = leader_span(&row.cells, column_index);
        cell_spans[background_index] = cells;
        if cell.attributes.conceal {
            continue;
        }
        let column = u32::try_from(column_index).context("column fits u32")?;
        let row_number = u32::try_from(row_index).context("row fits u32")?;
        if cell.attributes.underline != UnderlineStyle::None || cell.attributes.strikethrough {
            let underline_color = wire_color(
                cell.attributes.underline_color_source,
                cell.attributes.underline_color,
                &snapshot.palette,
                foreground,
            );
            decorations.push(DecorationSpan {
                column,
                row: row_number,
                cells,
                underline: cell.attributes.underline,
                strikethrough: cell.attributes.strikethrough,
                underline_color,
                underline_uses_foreground: cell.attributes.underline_color_source
                    == ColorSource::Default,
                strike_color: foreground,
                metrics,
            });
        }
        if joined[column_index] || !cell_is_renderable(cell) {
            continue;
        }
        let mut characters = cell.content.chars();
        if let (Some(character), None) = (characters.next(), characters.next())
            && let Ok(glyph) = u16::try_from(u32::from(character))
        {
            let key = GlyphKey {
                face: BOX_DRAWING_FACE,
                glyph,
            };
            let slot = if let Some(slot) = cache.get_index(&key) {
                Some(slot)
            } else {
                let thickness = box_drawing::default_thickness(cell_width, cell_height, scale);
                box_drawing::generate(character, cell_width, cell_height, thickness).map(|mask| {
                    cache.insert(
                        key,
                        Arc::new(CachedGlyph {
                            content: Content::Mask,
                            left: 0,
                            top: baseline,
                            width: mask.width,
                            height: mask.height,
                            data: mask.data,
                        }),
                    )
                })
            };
            if let Some(cache_index) = slot {
                glyphs.push(SnapshotGlyph {
                    key,
                    cache_index,
                    column,
                    row: row_number,
                    cells,
                    cluster_advance: u32_to_f32(cell_width),
                    x_offset: 0.0,
                    y_offset: 0.0,
                    foreground,
                });
                continue;
            }
        }
        let (face_index, content) =
            match select_face_for_text(faces, &cell.content, &cell.attributes) {
                Ok(face_index) => (face_index, cell.content.as_str()),
                Err(_) => (primary_face_index(&cell.attributes), "\u{fffd}"),
            };
        let shaped_glyphs = with_font_ref(&faces[face_index], |font, coords| {
            let mut shaped_glyphs = Vec::new();
            let mut shaper = shape_context
                .builder(font)
                .size(font_size)
                .normalized_coords(coords)
                .features(font_features.iter())
                .build();
            shaper.add_str(content);
            shaper.shape_with(|cluster| {
                let advance = cluster.advance();
                let mut pen = 0.0;
                for glyph in cluster.glyphs {
                    shaped_glyphs.push((glyph.id, advance, pen + glyph.x, glyph.y));
                    pen += glyph.advance;
                }
            });
            Ok(shaped_glyphs)
        })?;
        for (glyph_id, cluster_advance, x_offset, y_offset) in shaped_glyphs {
            let key = GlyphKey {
                face: face_index,
                glyph: glyph_id,
            };
            let cache_index = cache.get_or_insert_with(key, || {
                snapshot_glyph(faces, face_index, glyph_id, font_size)
            })?;
            let cluster_advance = if face_index == SNAPSHOT_EMOJI {
                f32::from(
                    i16::try_from(snapshot_color_advance(
                        faces, face_index, glyph_id, font_size,
                    )?)
                    .context("color glyph advance fits i16")?,
                )
            } else {
                cluster_advance.trunc()
            };
            glyphs.push(SnapshotGlyph {
                key,
                cache_index,
                column,
                row: row_number,
                cells,
                cluster_advance,
                x_offset,
                y_offset,
                foreground,
            });
        }
    }
    glyphs[row_glyph_start..].sort_by_key(|glyph| glyph.column);
    Ok(())
}

/// Source cells select grid pens; advances only place glyphs within a cluster.
/// Failed run shaping leaves all of that run to the existing per-cell fallback.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one bounded ASCII run transaction retains explicit renderer inputs"
)]
fn prepare_ascii_runs(
    snapshot: &TerminalSnapshot,
    row_index: usize,
    faces: &[FontFace],
    font_size: f32,
    mode: FontLigatures,
    features: &FeatureSettings,
    context: &mut ShapeContext,
    glyphs: &mut Vec<SnapshotGlyph>,
    cache: &mut GlyphTable,
    default_foreground: [u8; 3],
    default_background: [u8; 3],
) -> Result<Vec<bool>> {
    use super::shaping::{LogicalCell, shape_run};
    let row = &snapshot.visible_rows[row_index];
    let cells = &row.cells[..row.cells.len().min(snapshot.columns)];
    let eligible_faces: Vec<_> = cells
        .iter()
        .enumerate()
        .map(|(column, cell)| {
            (cell.content.len() == 1
                && (b' '..=b'~').contains(&cell.content.as_bytes()[0])
                && cell.spacer_remaining.is_none()
                && leader_span(cells, column) == 1
                && !cell.attributes.conceal)
                .then(|| select_face_for_text(faces, &cell.content, &cell.attributes).ok())
                .flatten()
        })
        .collect();
    let cursor_column = (mode == FontLigatures::Cursor)
        .then(|| {
            snapshot_cursor(
                snapshot,
                u32::try_from(snapshot.columns).expect("bounded columns"),
                u32::try_from(snapshot.rows).expect("bounded rows"),
            )
        })
        .flatten()
        .filter(|(_, row)| *row as usize == row_index)
        .map(|(column, _)| column as usize);
    let mut joined = vec![false; snapshot.columns];
    let mut start = 0;
    while start < cells.len() {
        let Some(face) = eligible_faces[start] else {
            start += 1;
            continue;
        };
        let mut end = start + 1;
        while end < cells.len()
            && eligible_faces[end] == Some(face)
            && cells[end].attributes == cells[start].attributes
            && cursor_column != Some(end)
            && cursor_column != Some(end - 1)
        {
            end += 1;
        }
        let input: Vec<_> = (start..end)
            .map(|column| LogicalCell {
                text: &cells[column].content,
                column,
                width: 1,
            })
            .collect();
        let run = with_font_ref(&faces[face], |font, coords| {
            shape_run(
                context,
                font,
                coords,
                &input,
                snapshot.columns,
                font_size,
                features,
            )
        });
        if let Ok(run) = run
            && run
                .clusters
                .iter()
                .flat_map(|cluster| &cluster.glyphs)
                .all(|glyph| {
                    glyph.id != 0
                        && glyph.x.is_finite()
                        && glyph.y.is_finite()
                        && glyph.advance.is_finite()
                })
        {
            let foreground = rendition_colors(
                &cells[start].attributes,
                &snapshot.palette,
                default_foreground,
                default_background,
            )
            .0;
            for cluster in run.clusters {
                let advance = cluster
                    .glyphs
                    .iter()
                    .map(|glyph| glyph.advance)
                    .sum::<f32>();
                let mut pen = 0.0;
                for glyph in cluster.glyphs {
                    let key = GlyphKey {
                        face,
                        glyph: glyph.id,
                    };
                    let cache_index = cache.get_or_insert_with(key, || {
                        snapshot_glyph(faces, face, glyph.id, font_size)
                    })?;
                    let cached = cache.get_by_slot(cache_index, key);
                    // Spaces remain shaping context, but empty masks need no placement or repaint.
                    if cached.width != 0 && cached.height != 0 {
                        glyphs.push(SnapshotGlyph {
                            key,
                            cache_index,
                            column: u32::try_from(cluster.source.columns.start)
                                .expect("bounded column"),
                            row: u32::try_from(row_index).expect("bounded row"),
                            cells: u32::try_from(cluster.source.columns.len())
                                .expect("bounded span"),
                            cluster_advance: advance,
                            x_offset: pen + glyph.x,
                            y_offset: glyph.y,
                            foreground,
                        });
                    }
                    pen += glyph.advance;
                }
            }
            joined[start..end].fill(true);
        }
        start = end;
    }
    Ok(joined)
}

pub(super) fn cell_is_renderable(cell: &splinterm_protocol::TerminalCell) -> bool {
    !cell.content.is_empty()
        && !cell.content.bytes().all(|byte| byte == b' ')
        && cell.spacer_remaining.is_none()
        && !cell.attributes.conceal
}

pub(super) fn leader_span(cells: &[splinterm_protocol::TerminalCell], leader: usize) -> u32 {
    let mut span = 1_u32;
    for following in cells.iter().skip(leader + 1) {
        if following
            .spacer_remaining
            .is_none_or(|remaining| remaining == 0)
        {
            break;
        }
        span = span.saturating_add(1);
    }
    span
}

pub(super) fn select_face_for_text(
    faces: &[FontFace],
    text: &str,
    attributes: &CellAttributes,
) -> Result<usize> {
    let primary = primary_face_index(attributes);
    [primary, SNAPSHOT_CJK, SNAPSHOT_EMOJI]
        .into_iter()
        .chain(SNAPSHOT_FALLBACK_START..faces.len())
        .find(|index| {
            let face = &faces[*index];
            face.covers_text(text)
                && with_font_ref(face, |font, _coords| {
                    Ok(text
                        .chars()
                        .all(|character| font.charmap().map(character) != 0))
                })
                .unwrap_or(false)
        })
        .with_context(|| format!("no Fontconfig face covers snapshot cell {text:?}"))
}

pub(super) fn primary_face_index(attributes: &CellAttributes) -> usize {
    match (attributes.bold, attributes.italic) {
        (false, false) => SNAPSHOT_PRIMARY_REGULAR,
        (true, false) => SNAPSHOT_PRIMARY_BOLD,
        (false, true) => SNAPSHOT_PRIMARY_ITALIC,
        (true, true) => SNAPSHOT_PRIMARY_BOLD_ITALIC,
    }
}

pub(super) fn packed_rgb(value: u32) -> [u8; 3] {
    [
        u8::try_from((value >> 16) & 0xff).expect("red fits"),
        u8::try_from((value >> 8) & 0xff).expect("green fits"),
        u8::try_from(value & 0xff).expect("blue fits"),
    ]
}

#[cfg(test)]
pub(super) fn default_foreground() -> [u8; 3] {
    [0xeb, 0xeb, 0xeb]
}
#[cfg(test)]
pub(super) fn default_background() -> [u8; 3] {
    [0x0e, 0x12, 0x16]
}

pub(super) fn wire_color(
    source: ColorSource,
    value: u32,
    palette: &[u32],
    default: [u8; 3],
) -> [u8; 3] {
    match source {
        ColorSource::Default => default,
        ColorSource::Base16 | ColorSource::Base256 => usize::try_from(value)
            .ok()
            .and_then(|index| palette.get(index))
            .copied()
            .map_or(default, packed_rgb),
        ColorSource::Rgb => packed_rgb(value),
    }
}

pub(super) fn rendition_colors(
    attributes: &CellAttributes,
    palette: &[u32],
    default_foreground: [u8; 3],
    default_background: [u8; 3],
) -> ([u8; 3], [u8; 3]) {
    let mut foreground = wire_color(
        attributes.foreground_source,
        attributes.foreground,
        palette,
        default_foreground,
    );
    let mut background = wire_color(
        attributes.background_source,
        attributes.background,
        palette,
        default_background,
    );
    if attributes.reverse {
        std::mem::swap(&mut foreground, &mut background);
    }
    if attributes.dim {
        for component in &mut foreground {
            *component = u8::try_from(u16::from(*component) * 2 / 3).expect("dimmed color fits u8");
        }
    }
    (foreground, background)
}
