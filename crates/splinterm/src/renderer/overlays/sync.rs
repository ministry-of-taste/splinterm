//! Synchronize-panes high-contrast warning banner and pane border tint helper.

use anyhow::Result;

use crate::{
    color::{NON_TEXT_MIN_CONTRAST, contrast_floor_toward, mix_encoded},
    geometry::Rect,
    theme::ChromeRoles,
};

use super::{
    super::{
        ChromeTextStyle, RenderContext,
        raster::{blend_rect, fill_rect},
    },
    chrome_box::{BOX_EDGE, ChromeBox, ChromePainter, border_width, opaque},
    chrome_rows::{ROW_PADDING, text_cells},
    picker::{PickerTextAlignment, SessionPickerPalette, SessionPickerTextCache},
    strip_box::{STRIP_HEIGHT, handoff_banner_layout},
};

/// Logical px from the panel's side to its content row (matches `strip_box`).
const SYNC_STRIP_INSET: u32 = BOX_EDGE + ROW_PADDING;
/// Logical px between the inside of the frame and the content row.
const SYNC_STRIP_PADDING: u32 = 10;
/// Subtle inner border wash alpha blended along synced pane edges.
const SYNC_BORDER_WASH_ALPHA: u8 = 44;

/// Content displayed in the synchronize-panes broadcast warning banner.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui synchronize-panes mode"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SyncPanesBanner<'a> {
    /// Number of visible controlled panes currently receiving broadcast input.
    pub(crate) pane_count: usize,
    /// Optional keybinding label shown in the bottom frame legend (e.g. `"ctrl+shift+s"`).
    pub(crate) toggle_key: Option<&'a str>,
    /// Uses `danger` framing when `true`, otherwise high-contrast `warning`.
    pub(crate) danger_emphasis: bool,
}

impl SyncPanesBanner<'_> {
    fn label(self) -> String {
        if self.pane_count == 1 {
            "Broadcasting input to 1 pane".to_owned()
        } else {
            format!("Broadcasting input to {} panes", self.pane_count)
        }
    }
}

fn scaled(logical: u32, scale_120: u32) -> u32 {
    logical.saturating_mul(scale_120).div_ceil(120).max(1)
}

fn content_row(panel: Rect, scale_120: u32) -> Rect {
    let x = scaled(SYNC_STRIP_INSET, scale_120).min(panel.width / 2);
    let y = scaled(BOX_EDGE + SYNC_STRIP_PADDING, scale_120).min(panel.height / 2);
    Rect {
        x: panel.x.saturating_add(x),
        y: panel.y.saturating_add(y),
        width: panel.width.saturating_sub(x.saturating_mul(2)),
        height: panel.height.saturating_sub(y.saturating_mul(2)),
    }
}

/// Computes the top-centre banner rectangle for synchronize-panes mode inside
/// `terminal`, avoiding `avoid` (such as a history or handoff strip).
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui synchronize-panes mode"
)]
#[must_use]
pub(crate) fn sync_panes_banner_layout(
    terminal: Rect,
    avoid: Option<Rect>,
    content_width: u32,
    scale_120: u32,
) -> Option<Rect> {
    let _ = STRIP_HEIGHT;
    handoff_banner_layout(terminal, avoid, content_width, scale_120)
}

/// Paints the persistent high-contrast synchronize-panes warning banner inside
/// `terminal`. Returns its panel rectangle (`strip_bounds` adds the shadow for damage).
#[allow(
    dead_code,
    clippy::too_many_arguments,
    reason = "sync banner painter keeps geometry, palette, and text cache explicit"
)]
pub(crate) fn paint_sync_panes_banner(
    cache: &mut SessionPickerTextCache,
    context: &RenderContext,
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    terminal: Rect,
    avoid: Option<Rect>,
    scale_120: u32,
    renderer_generation: u64,
    palette: SessionPickerPalette,
    banner: SyncPanesBanner<'_>,
) -> Result<Option<Rect>> {
    if scale_120 == 0 {
        return Ok(None);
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
    let (cell_width, _) = painter.cell(ChromeTextStyle::Regular)?;
    let (box_cell_width, _) = painter.box_cell()?;
    let label = banner.label();
    let content_cells = text_cells(&label).saturating_add(2);
    let toggle_sanitized = banner.toggle_key.map(|key| {
        key.chars()
            .filter(|character| !character.is_control())
            .take(32)
            .collect::<String>()
    });
    let legend_pair: Vec<(&str, &str)> = toggle_sanitized
        .as_deref()
        .filter(|key| !key.is_empty())
        .map(|key| vec![(key, "stop")])
        .unwrap_or_default();
    let legend_cells = legend_pair
        .iter()
        .map(|(key, verb)| text_cells(key) + 1 + text_cells(verb))
        .sum::<u32>();
    let content_width = content_cells.saturating_mul(cell_width).max(
        legend_cells
            .saturating_mul(box_cell_width)
            .saturating_add(scaled(2 * BOX_EDGE, scale_120)),
    );
    let Some(panel) = sync_panes_banner_layout(terminal, avoid, content_width, scale_120) else {
        painter.finish();
        return Ok(None);
    };
    let accent = if banner.danger_emphasis {
        palette.danger
    } else {
        palette.warning
    };
    let box_cell = painter.box_cell()?;
    let chrome = ChromeBox {
        title: "sync input",
        right_label: &[],
        right_active: None,
        legend: &legend_pair,
    }
    .layout(panel, scale_120, box_cell);
    chrome.paint_surface(&mut painter, &palette);
    let row = content_row(panel, scale_120);
    let row_right = row.x.saturating_add(row.width);
    let start = row.x.saturating_add(
        row.width
            .saturating_sub(content_cells.saturating_mul(cell_width))
            / 2,
    );
    painter.text(
        "!",
        ChromeTextStyle::Bold,
        Rect {
            x: start,
            width: cell_width.min(row_right.saturating_sub(start)),
            ..row
        },
        PickerTextAlignment::Left,
        accent,
    )?;
    let label_x = start.saturating_add(cell_width.saturating_mul(2));
    painter.text(
        &label,
        ChromeTextStyle::Bold,
        Rect {
            x: label_x,
            width: row_right.saturating_sub(label_x),
            ..row
        },
        PickerTextAlignment::Left,
        palette.primary,
    )?;
    chrome.paint_frame(&mut painter, &palette, accent)?;
    painter.finish();
    Ok(Some(panel))
}

/// Computes the high-contrast border color for a pane participating in
/// synchronize-panes broadcast, keeping >= 3:1 non-text contrast against `surface`.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui synchronize-panes mode"
)]
#[must_use]
pub(crate) fn sync_pane_border_color(
    roles: ChromeRoles,
    focused: bool,
    danger_emphasis: bool,
) -> u32 {
    let base = if danger_emphasis {
        roles.danger
    } else {
        roles.warning
    };
    let target = if focused {
        base
    } else {
        mix_encoded(base, roles.divider, 0.25)
    };
    contrast_floor_toward(target, roles.text, roles.surface, NON_TEXT_MIN_CONTRAST)
}

fn rect_tuple(rect: Rect) -> (i32, i32, u32, u32) {
    (
        i32::try_from(rect.x).unwrap_or(i32::MAX),
        i32::try_from(rect.y).unwrap_or(i32::MAX),
        rect.width,
        rect.height,
    )
}

/// Paints an unmistakable high-contrast border tint around the inner perimeter of
/// a synchronized pane (2 logical px scaled when focused, 1 logical px unfocused,
/// plus a subtle inner halo line).
#[allow(
    dead_code,
    clippy::too_many_arguments,
    reason = "pane border tint painter keeps geometry, scale, color, and focus explicit"
)]
pub(crate) fn paint_sync_pane_border_tint(
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    pane: Rect,
    scale_120: u32,
    border_color: u32,
    focused: bool,
) {
    if scale_120 == 0 || pane.width == 0 || pane.height == 0 {
        return;
    }
    let unit = border_width(scale_120);
    let thickness = if focused {
        unit.saturating_mul(2)
    } else {
        unit
    }
    .min(pane.width / 2)
    .min(pane.height / 2)
    .max(1);
    let solid = opaque(border_color);
    let right = pane.x.saturating_add(pane.width).saturating_sub(thickness);
    let bottom = pane.y.saturating_add(pane.height).saturating_sub(thickness);
    for edge in [
        Rect {
            height: thickness,
            ..pane
        },
        Rect {
            y: bottom,
            height: thickness,
            ..pane
        },
        Rect {
            width: thickness,
            ..pane
        },
        Rect {
            x: right,
            width: thickness,
            ..pane
        },
    ] {
        fill_rect(canvas, canvas_width, canvas_height, rect_tuple(edge), solid);
    }

    // Add a subtle 1-unit inner wash just inside the crisp border when room permits.
    let inner_x = pane.x.saturating_add(thickness);
    let inner_y = pane.y.saturating_add(thickness);
    let inner_w = pane.width.saturating_sub(thickness.saturating_mul(2));
    let inner_h = pane.height.saturating_sub(thickness.saturating_mul(2));
    if inner_w > unit.saturating_mul(2) && inner_h > unit.saturating_mul(2) {
        let [_, red, green, blue] = border_color.to_be_bytes();
        let wash = [red, green, blue, SYNC_BORDER_WASH_ALPHA];
        let inner = Rect {
            x: inner_x,
            y: inner_y,
            width: inner_w,
            height: inner_h,
        };
        let wash_right = inner.x.saturating_add(inner.width).saturating_sub(unit);
        let wash_bottom = inner.y.saturating_add(inner.height).saturating_sub(unit);
        for edge in [
            Rect {
                height: unit,
                ..inner
            },
            Rect {
                y: wash_bottom,
                height: unit,
                ..inner
            },
            Rect {
                y: inner.y.saturating_add(unit),
                width: unit,
                height: inner.height.saturating_sub(unit.saturating_mul(2)),
                ..inner
            },
            Rect {
                x: wash_right,
                y: inner.y.saturating_add(unit),
                width: unit,
                height: inner.height.saturating_sub(unit.saturating_mul(2)),
            },
        ] {
            blend_rect(canvas, canvas_width, canvas_height, rect_tuple(edge), wash);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        color::{NON_TEXT_MIN_CONTRAST, contrast_ratio},
        config::ResolvedTheme,
    };

    use super::{super::picker::session_picker_palette, *};

    #[test]
    fn sync_pane_border_color_keeps_non_text_contrast_floor() {
        let roles = ResolvedTheme::default().roles;
        for focused in [false, true] {
            for danger in [false, true] {
                let color = sync_pane_border_color(roles, focused, danger);
                assert!(contrast_ratio(color, roles.surface) >= NON_TEXT_MIN_CONTRAST);
            }
        }
    }

    #[test]
    fn paint_sync_panes_banner_draws_and_avoids_overlapping_strip() {
        let terminal = Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 200,
        };
        let mut canvas = vec![0_u8; 800 * 200 * 4];
        let mut cache = SessionPickerTextCache::default();
        let context = RenderContext::new(u16::MAX);
        let palette = session_picker_palette(ResolvedTheme::default());
        let avoid = Rect {
            x: 520,
            y: 8,
            width: 260,
            height: 68,
        };
        let panel = paint_sync_panes_banner(
            &mut cache,
            &context,
            &mut canvas,
            800,
            200,
            terminal,
            Some(avoid),
            120,
            1,
            palette,
            SyncPanesBanner {
                pane_count: 3,
                toggle_key: Some("ctrl+shift+s"),
                danger_emphasis: true,
            },
        )
        .unwrap()
        .expect("banner fits 800x200 terminal");
        assert!(panel.x + panel.width <= avoid.x || panel.y >= avoid.y + avoid.height);
        assert!(canvas.as_chunks::<4>().0.iter().any(|px| px[3] == u8::MAX));
    }

    #[test]
    fn paint_sync_pane_border_tint_marks_outer_edges_and_preserves_center() {
        let pane = Rect {
            x: 10,
            y: 10,
            width: 60,
            height: 40,
        };
        let mut canvas = vec![0_u8; 80 * 60 * 4];
        let color = 0x00ff_aa00;
        paint_sync_pane_border_tint(&mut canvas, 80, 60, pane, 120, color, true);
        let pixel = |x: usize, y: usize| {
            let idx = (y * 80 + x) * 4;
            [
                canvas[idx],
                canvas[idx + 1],
                canvas[idx + 2],
                canvas[idx + 3],
            ]
        };
        assert_eq!(pixel(10, 10), [0x00, 0xaa, 0xff, 0xff]);
        assert_eq!(pixel(11, 11), [0x00, 0xaa, 0xff, 0xff]);
        assert_eq!(pixel(40, 30), [0, 0, 0, 0], "pane interior untouched");
    }
}
