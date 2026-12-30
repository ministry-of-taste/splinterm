//! Quick-Select / Hint badge painter: high-contrast prefix-free label chips
//! anchored to terminal cell coordinates.

use anyhow::Result;

use crate::{
    color::{TEXT_MIN_CONTRAST, contrast_corrected, contrast_floor_toward, mix_encoded},
    geometry::{Rect, WindowGeometry},
    theme::ChromeRoles,
};

use super::{
    super::{ChromeTextStyle, RenderContext},
    chrome_box::{ChromePainter, border_width, opaque, paint_outline},
    chrome_rows::text_cells,
    picker::{PickerTextAlignment, SessionPickerTextCache},
};

/// Maximum characters rendered inside one quick-select hint chip.
const MAX_HINT_LABEL_CHARS: usize = 8;
/// Logical horizontal padding inside a hint chip on each side of its label.
const HINT_CHIP_PAD_X: u32 = 3;
/// Logical underline height under the matched span when requested.
const HINT_UNDERLINE_HEIGHT: u32 = 2;

/// One quick-select hint badge anchored at `(column, row)` in a pane grid.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui quick-select overlay"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HintBadge<'a> {
    /// Prefix-free home-row label (sanitized and bounded before painting).
    pub(crate) label: &'a str,
    /// Anchor column in the terminal grid.
    pub(crate) column: u32,
    /// Anchor row in the terminal grid.
    pub(crate) row: u32,
    /// Matched target span on this row (0 disables the subtle span underline).
    pub(crate) span_columns: u32,
    /// Number of leading label characters already typed by the user.
    pub(crate) matched_prefix_len: usize,
    /// Whether this badge is the actively highlighted candidate.
    pub(crate) highlighted: bool,
}

/// High-contrast WCAG AA palette for quick-select hint chips.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui quick-select overlay"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HintBadgePalette {
    pub(crate) chip_fill: u32,
    pub(crate) chip_text: u32,
    pub(crate) matched_prefix_text: u32,
    pub(crate) active_fill: u32,
    pub(crate) active_text: u32,
    pub(crate) border: u32,
    pub(crate) target_underline: u32,
}

#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui quick-select overlay"
)]
impl HintBadgePalette {
    /// Derives guaranteed >= 4.5:1 text contrast colors from theme chrome roles.
    #[must_use]
    pub(crate) fn from_roles(roles: ChromeRoles) -> Self {
        let chip_fill = roles.warning;
        let chip_text = contrast_corrected(roles.surface, chip_fill);
        let matched_prefix_text = contrast_floor_toward(
            mix_encoded(chip_text, chip_fill, 0.35),
            chip_text,
            chip_fill,
            TEXT_MIN_CONTRAST,
        );
        let active_fill = roles.accent;
        let active_text = contrast_corrected(roles.surface, active_fill);
        let border = contrast_corrected(roles.surface, chip_fill);
        Self {
            chip_fill,
            chip_text,
            matched_prefix_text,
            active_fill,
            active_text,
            border,
            target_underline: roles.accent,
        }
    }
}

fn sanitize_hint_label(label: &str) -> String {
    label
        .chars()
        .filter(|character| !character.is_control() && !character.is_whitespace())
        .take(MAX_HINT_LABEL_CHARS)
        .collect()
}

/// Computes the buffer-pixel chip rectangle for a hint label anchored at `(column, row)`,
/// clamped inside `geometry.visible_grid_rect` so badges near pane edges stay legible.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui quick-select overlay"
)]
#[must_use]
pub(crate) fn hint_badge_rect(
    geometry: &WindowGeometry,
    column: u32,
    row: u32,
    label_cells: u32,
    chrome_cell: (u32, u32),
    scale_120: u32,
) -> Option<Rect> {
    if scale_120 == 0 || label_cells == 0 {
        return None;
    }
    let cell = geometry.cell_rect(column, row)?;
    let grid = geometry.visible_grid_rect;
    if grid.width == 0 || grid.height == 0 {
        return None;
    }
    let border = border_width(scale_120);
    let pad_x = HINT_CHIP_PAD_X.saturating_mul(scale_120).div_ceil(120);
    let natural_width = label_cells
        .saturating_mul(chrome_cell.0.max(1))
        .saturating_add(pad_x.saturating_mul(2))
        .saturating_add(border.saturating_mul(2));
    let width = natural_width.min(grid.width);
    let height = cell
        .height
        .max(chrome_cell.1.saturating_add(border.saturating_mul(2)))
        .min(grid.height);
    let grid_right = grid.x.saturating_add(grid.width);
    let grid_bottom = grid.y.saturating_add(grid.height);
    let x = cell.x.max(grid.x).min(grid_right.saturating_sub(width));
    let y = cell.y.max(grid.y).min(grid_bottom.saturating_sub(height));
    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

/// Paints all quick-select hint badges over a terminal pane and returns their
/// painted buffer-pixel rectangles for exact Wayland surface damage.
#[allow(
    dead_code,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "hint badge overlay keeps geometry, palette, and text cache explicit"
)]
pub(crate) fn paint_hint_badges(
    cache: &mut SessionPickerTextCache,
    context: &RenderContext,
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    geometry: &WindowGeometry,
    scale_120: u32,
    renderer_generation: u64,
    palette: HintBadgePalette,
    badges: &[HintBadge<'_>],
) -> Result<Vec<Rect>> {
    if scale_120 == 0 || badges.is_empty() {
        return Ok(Vec::new());
    }
    let mut painter = ChromePainter::new(
        cache,
        context,
        canvas,
        canvas_width,
        canvas_height,
        scale_120,
        renderer_generation,
    );
    let bold_cell = painter.cell(ChromeTextStyle::Bold)?;
    let border = painter.border();
    let pad_x = painter.scaled(HINT_CHIP_PAD_X);
    let underline_height = painter.scaled(HINT_UNDERLINE_HEIGHT).max(1);
    let grid = geometry.visible_grid_rect;
    let grid_right = grid.x.saturating_add(grid.width);
    let mut chip_rects = Vec::with_capacity(badges.len());

    for badge in badges {
        let label = sanitize_hint_label(badge.label);
        if label.is_empty() {
            continue;
        }
        if badge.span_columns > 0
            && let Some(cell) = geometry.cell_rect(badge.column, badge.row)
        {
            let span_width = cell
                .width
                .saturating_mul(badge.span_columns)
                .min(grid_right.saturating_sub(cell.x));
            if span_width > 0 {
                let line_y = cell
                    .y
                    .saturating_add(cell.height.saturating_sub(underline_height));
                painter.fill(
                    Rect {
                        x: cell.x,
                        y: line_y,
                        width: span_width,
                        height: underline_height.min(cell.height),
                    },
                    opaque(palette.target_underline),
                );
            }
        }
        let label_cells = text_cells(&label).max(1);
        let Some(chip) = hint_badge_rect(
            geometry,
            badge.column,
            badge.row,
            label_cells,
            bold_cell,
            scale_120,
        ) else {
            continue;
        };
        let (fill, text_color) = if badge.highlighted {
            (palette.active_fill, palette.active_text)
        } else {
            (palette.chip_fill, palette.chip_text)
        };
        painter.fill(chip, opaque(fill));
        paint_outline(&mut painter, chip, border, palette.border);

        let inner_x = chip.x.saturating_add(border).saturating_add(pad_x);
        let inner_right = chip
            .x
            .saturating_add(chip.width)
            .saturating_sub(border)
            .saturating_sub(pad_x)
            .max(inner_x);
        let inner = Rect {
            x: inner_x,
            y: chip.y,
            width: inner_right.saturating_sub(inner_x),
            height: chip.height,
        };
        let prefix_chars = badge.matched_prefix_len.min(label.chars().count());
        if prefix_chars > 0 && prefix_chars < label.chars().count() {
            let split_byte = label
                .char_indices()
                .nth(prefix_chars)
                .map_or(label.len(), |(index, _)| index);
            let (prefix, rest) = label.split_at(split_byte);
            let prefix_width = text_cells(prefix)
                .saturating_mul(bold_cell.0.max(1))
                .min(inner.width);
            painter.text(
                prefix,
                ChromeTextStyle::Bold,
                Rect {
                    width: prefix_width,
                    ..inner
                },
                PickerTextAlignment::Left,
                palette.matched_prefix_text,
            )?;
            let rest_x = inner.x.saturating_add(prefix_width);
            painter.text(
                rest,
                ChromeTextStyle::Bold,
                Rect {
                    x: rest_x,
                    width: inner_right.saturating_sub(rest_x),
                    ..inner
                },
                PickerTextAlignment::Left,
                text_color,
            )?;
        } else {
            painter.text(
                &label,
                ChromeTextStyle::Bold,
                inner,
                PickerTextAlignment::Center,
                text_color,
            )?;
        }
        chip_rects.push(chip);
    }

    painter.finish();
    Ok(chip_rects)
}

#[cfg(test)]
mod tests {
    use crate::{
        color::{TEXT_MIN_CONTRAST, contrast_ratio},
        config::ResolvedTheme,
        geometry::{CellGeometry, TerminalPadding, WindowGeometry},
    };

    use super::*;

    fn test_geometry() -> WindowGeometry {
        let cell = CellGeometry::from_metrics(10, 20, 16, 4, 16).unwrap();
        WindowGeometry::for_grid(20, 6, cell, TerminalPadding::uniform(4), 120).unwrap()
    }

    #[test]
    fn hint_palette_enforces_wcag_aa_contrast_across_themes() {
        let dark = ResolvedTheme::default().roles;
        let mut light = dark;
        light.surface = 0x00f4_f6f8;
        light.surface_raised = 0x00ff_ffff;
        light.text = 0x001a_1e24;
        light.warning = 0x00c2_7a00;
        light.accent = 0x001d_63dc;
        for roles in [dark, light] {
            let palette = HintBadgePalette::from_roles(roles);
            assert!(contrast_ratio(palette.chip_text, palette.chip_fill) >= TEXT_MIN_CONTRAST);
            assert!(
                contrast_ratio(palette.matched_prefix_text, palette.chip_fill) >= TEXT_MIN_CONTRAST
            );
            assert!(contrast_ratio(palette.active_text, palette.active_fill) >= TEXT_MIN_CONTRAST);
        }
    }

    #[test]
    fn hint_badge_rect_clamps_near_right_edge_and_rejects_out_of_grid() {
        let geometry = test_geometry();
        let right_edge = hint_badge_rect(&geometry, 19, 0, 3, (10, 20), 120).unwrap();
        assert!(
            right_edge.x + right_edge.width
                <= geometry.visible_grid_rect.x + geometry.visible_grid_rect.width
        );
        assert!(hint_badge_rect(&geometry, 20, 0, 2, (10, 20), 120).is_none());
        assert!(hint_badge_rect(&geometry, 0, 0, 0, (10, 20), 120).is_none());
        assert!(hint_badge_rect(&geometry, 0, 0, 2, (10, 20), 0).is_none());
    }

    #[test]
    fn paint_hint_badges_renders_sanitized_chips_and_underlines() {
        let geometry = test_geometry();
        let width = geometry.buffer_width();
        let height = geometry.buffer_height();
        let mut canvas = vec![0_u8; usize::try_from(width * height * 4).unwrap()];
        let mut cache = SessionPickerTextCache::default();
        let context = RenderContext::new(u16::MAX);
        let palette = HintBadgePalette::from_roles(ResolvedTheme::default().roles);
        let painted = paint_hint_badges(
            &mut cache,
            &context,
            &mut canvas,
            width,
            height,
            &geometry,
            120,
            1,
            palette,
            &[
                HintBadge {
                    label: "ab",
                    column: 1,
                    row: 1,
                    span_columns: 6,
                    matched_prefix_len: 1,
                    highlighted: false,
                },
                HintBadge {
                    label: "f\x07\n",
                    column: 10,
                    row: 2,
                    span_columns: 0,
                    matched_prefix_len: 0,
                    highlighted: true,
                },
                HintBadge {
                    label: "\x1b\t ",
                    column: 0,
                    row: 0,
                    span_columns: 0,
                    matched_prefix_len: 0,
                    highlighted: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(painted.len(), 2, "control-only badge is skipped");
        assert!(canvas.as_chunks::<4>().0.iter().any(|px| px[3] == u8::MAX));
    }
}
