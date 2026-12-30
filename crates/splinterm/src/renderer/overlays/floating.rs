//! Floating scratchpad pane frame/shadow/border painter and unforgeable
//! remote origin pill badge painter.

use anyhow::Result;

use crate::{color::contrast_corrected, geometry::Rect, theme::ChromeRoles};

use super::{
    super::{ChromeTextStyle, RenderContext},
    chrome_box::{
        BOX_CLEARANCE, BOX_EDGE, BOX_FRAME_INSET, BOX_SHADOW_OFFSET, ChromeBox, ChromePainter,
        border_width, opaque, paint_outline, shadow_rect,
    },
    chrome_rows::text_cells,
    picker::{PickerTextAlignment, SessionPickerPalette, SessionPickerTextCache},
};

/// Minimum logical width/height of a floating pane panel.
const FLOATING_MIN_EXTENT: u32 = 48;
/// Logical padding between the inside of the vertical floating frame and the inner terminal viewport.
const FLOATING_INNER_PAD: u32 = 4;
/// Logical horizontal inset from a floating panel's left/right edge to its terminal viewport.
pub(crate) const FLOATING_FRAME_INSET_X: u32 = BOX_EDGE + FLOATING_INNER_PAD;
/// Logical vertical inset from a floating panel's top/bottom edge to its terminal viewport,
/// keeping the frame-centered title and right label completely clear of terminal cells.
pub(crate) const FLOATING_FRAME_INSET_Y: u32 = BOX_EDGE + BOX_CLEARANCE;
/// Logical horizontal padding inside a remote origin pill on each side of the profile label.
const PILL_PAD_X: u32 = 6;
/// Maximum display characters shown in one remote origin pill.
const MAX_REMOTE_PILL_CHARS: usize = 32;

/// Visual metadata for one floating scratchpad pane frame.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui floating scratchpad panes"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FloatingPaneFrame<'a> {
    pub(crate) title: &'a str,
    pub(crate) focused: bool,
    pub(crate) right_label: Option<&'a str>,
    pub(crate) legend: &'a [(&'a str, &'a str)],
}

/// Computed buffer-pixel geometry for a floating scratchpad pane.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui floating scratchpad panes"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FloatingPaneLayout {
    /// Bounding union of `panel` and `shadow` for exact Wayland damage.
    pub(crate) outer_bounds: Rect,
    /// Outer panel surface rectangle.
    pub(crate) panel: Rect,
    /// Hard offset drop shadow rectangle.
    pub(crate) shadow: Rect,
    /// Inner terminal viewport rectangle where `SnapshotFrame` paints.
    pub(crate) content: Rect,
}

fn scaled(logical: u32, scale_120: u32) -> u32 {
    logical.saturating_mul(scale_120).div_ceil(120).max(1)
}

/// Pure deterministic layout for a floating scratchpad pane occupying `panel`
/// (in buffer pixels) at `scale_120`.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui floating scratchpad panes"
)]
#[must_use]
pub(crate) fn floating_pane_layout(panel: Rect, scale_120: u32) -> Option<FloatingPaneLayout> {
    if scale_120 == 0 {
        return None;
    }
    let min_extent = scaled(FLOATING_MIN_EXTENT, scale_120);
    if panel.width < min_extent || panel.height < min_extent {
        return None;
    }
    let inset_x = scaled(FLOATING_FRAME_INSET_X, scale_120).min(panel.width / 3);
    let inset_y = scaled(FLOATING_FRAME_INSET_Y, scale_120).min(panel.height / 3);
    let content = Rect {
        x: panel.x.saturating_add(inset_x),
        y: panel.y.saturating_add(inset_y),
        width: panel.width.saturating_sub(inset_x.saturating_mul(2)),
        height: panel.height.saturating_sub(inset_y.saturating_mul(2)),
    };
    if content.width == 0 || content.height == 0 {
        return None;
    }
    let shadow = shadow_rect(panel, scale_120);
    let offset = BOX_SHADOW_OFFSET.saturating_mul(scale_120).div_ceil(120);
    let outer_bounds = Rect {
        x: panel.x,
        y: panel.y,
        width: panel.width.saturating_add(offset),
        height: panel.height.saturating_add(offset),
    };
    Some(FloatingPaneLayout {
        outer_bounds,
        panel,
        shadow,
        content,
    })
}

/// Paints the hard drop shadow strictly outside `panel` (bottom and right strips)
/// so the shadow never darkens `content` or transparent glass inside `panel`.
fn paint_outer_shadow(painter: &mut ChromePainter<'_>, panel: Rect, shadow: Rect, color: [u8; 4]) {
    let right_x = panel.x.saturating_add(panel.width);
    let shadow_right = shadow.x.saturating_add(shadow.width);
    let bottom_y = panel.y.saturating_add(panel.height);
    let shadow_bottom = shadow.y.saturating_add(shadow.height);
    if shadow_right > right_x {
        painter.blend(
            Rect {
                x: right_x,
                y: shadow.y,
                width: shadow_right.saturating_sub(right_x),
                height: bottom_y.saturating_sub(shadow.y),
            },
            color,
        );
    }
    if shadow_bottom > bottom_y {
        painter.blend(
            Rect {
                x: shadow.x,
                y: bottom_y,
                width: shadow.width,
                height: shadow_bottom.saturating_sub(bottom_y),
            },
            color,
        );
    }
}

/// Paints the 4 border bands of `panel` around `content` so the terminal content
/// area inside `content` is never overwritten regardless of paint order.
fn paint_frame_ring(painter: &mut ChromePainter<'_>, panel: Rect, content: Rect, fill: [u8; 4]) {
    let top_h = content.y.saturating_sub(panel.y);
    let bottom_y = content.y.saturating_add(content.height);
    let bottom_h = panel
        .y
        .saturating_add(panel.height)
        .saturating_sub(bottom_y);
    let left_w = content.x.saturating_sub(panel.x);
    let right_x = content.x.saturating_add(content.width);
    let right_w = panel.x.saturating_add(panel.width).saturating_sub(right_x);
    if top_h > 0 {
        painter.fill(
            Rect {
                height: top_h,
                ..panel
            },
            fill,
        );
    }
    if bottom_h > 0 {
        painter.fill(
            Rect {
                y: bottom_y,
                height: bottom_h,
                ..panel
            },
            fill,
        );
    }
    if left_w > 0 {
        painter.fill(
            Rect {
                y: content.y,
                width: left_w,
                height: content.height,
                ..panel
            },
            fill,
        );
    }
    if right_w > 0 {
        painter.fill(
            Rect {
                x: right_x,
                y: content.y,
                width: right_w,
                height: content.height,
            },
            fill,
        );
    }
}

/// Paints a floating scratchpad pane's drop shadow, outer frame ring, focused or
/// unfocused border, top title/right-label knockouts, and bottom legend without
/// overwriting pixels inside `layout.content`.
#[allow(
    dead_code,
    clippy::too_many_arguments,
    reason = "floating frame painter keeps geometry, palette, and text cache explicit"
)]
pub(crate) fn paint_floating_pane_frame(
    cache: &mut SessionPickerTextCache,
    context: &RenderContext,
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    panel: Rect,
    scale_120: u32,
    renderer_generation: u64,
    palette: SessionPickerPalette,
    frame: FloatingPaneFrame<'_>,
) -> Result<Option<FloatingPaneLayout>> {
    let Some(layout) = floating_pane_layout(panel, scale_120) else {
        return Ok(None);
    };
    let mut painter = ChromePainter::new(
        cache,
        context,
        canvas,
        canvas_width,
        canvas_height,
        scale_120,
        renderer_generation,
    );
    let sanitized_title: String = frame
        .title
        .chars()
        .filter(|character| !character.is_control())
        .take(64)
        .collect();
    let sanitized_right = frame.right_label.map(|label| {
        label
            .chars()
            .filter(|character| !character.is_control())
            .take(32)
            .collect::<String>()
    });
    let right_slice: Vec<&str> = sanitized_right
        .as_deref()
        .filter(|label| !label.is_empty())
        .into_iter()
        .collect();
    let box_cell = painter.box_cell()?;
    let chrome = ChromeBox {
        title: if sanitized_title.is_empty() {
            "scratchpad"
        } else {
            &sanitized_title
        },
        right_label: &right_slice,
        right_active: None,
        legend: frame.legend,
    }
    .layout(layout.panel, scale_120, box_cell);

    paint_outer_shadow(&mut painter, layout.panel, layout.shadow, palette.shadow);
    paint_frame_ring(
        &mut painter,
        layout.panel,
        layout.content,
        palette.panel_fill,
    );

    let border_color = if frame.focused {
        palette.focused_frame
    } else {
        palette.frame
    };
    chrome.paint_frame(&mut painter, &palette, border_color)?;
    // Outer 1 px hairline around the floating card edge separates it from tiled panes.
    let _ = BOX_FRAME_INSET;
    let border = painter.border();
    paint_outline(&mut painter, layout.panel, border, border_color);

    painter.finish();
    Ok(Some(layout))
}

/// Unforgeable per-tab / header remote origin badge specification.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui mixed local+remote tabs"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RemoteOriginPill<'a> {
    /// Local SSH profile name (sanitized & capped before painting).
    pub(crate) profile: &'a str,
    /// Whether the tab/pane is currently active.
    pub(crate) active: bool,
    /// Displays warning styling while SSH auto-reconnect is in flight.
    pub(crate) reconnecting: bool,
}

/// High-contrast WCAG AA palette for remote origin pill badges.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui mixed local+remote tabs"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RemoteOriginPillPalette {
    pub(crate) fill: u32,
    pub(crate) text: u32,
    pub(crate) border: u32,
    pub(crate) reconnecting_fill: u32,
    pub(crate) reconnecting_text: u32,
    pub(crate) reconnecting_border: u32,
}

#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui mixed local+remote tabs"
)]
impl RemoteOriginPillPalette {
    #[must_use]
    pub(crate) fn from_roles(roles: ChromeRoles) -> Self {
        let fill = roles.remote_marker;
        let text = contrast_corrected(roles.surface, fill);
        let border = contrast_corrected(roles.surface_raised, fill);
        let reconnecting_fill = roles.warning;
        let reconnecting_text = contrast_corrected(roles.surface, reconnecting_fill);
        let reconnecting_border = contrast_corrected(roles.surface_raised, reconnecting_fill);
        Self {
            fill,
            text,
            border,
            reconnecting_fill,
            reconnecting_text,
            reconnecting_border,
        }
    }
}

fn sanitize_profile_name(profile: &str) -> String {
    let cleaned: String = profile
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_REMOTE_PILL_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "remote".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Computes the buffer-pixel rectangle for a remote origin pill inside `bounds`.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui mixed local+remote tabs"
)]
#[must_use]
pub(crate) fn remote_origin_pill_layout(
    bounds: Rect,
    profile: &str,
    chrome_cell: (u32, u32),
    scale_120: u32,
    right_aligned: bool,
) -> Option<Rect> {
    if scale_120 == 0 || bounds.width == 0 || bounds.height == 0 {
        return None;
    }
    let label = sanitize_profile_name(profile);
    let border = border_width(scale_120);
    let pad_x = PILL_PAD_X.saturating_mul(scale_120).div_ceil(120);
    let natural_width = text_cells(&label)
        .max(1)
        .saturating_mul(chrome_cell.0.max(1))
        .saturating_add(pad_x.saturating_mul(2))
        .saturating_add(border.saturating_mul(2));
    let width = natural_width.min(bounds.width);
    let height = chrome_cell
        .1
        .saturating_add(border.saturating_mul(2))
        .min(bounds.height);
    if width == 0 || height == 0 {
        return None;
    }
    let x = if right_aligned {
        bounds.x.saturating_add(bounds.width.saturating_sub(width))
    } else {
        bounds.x
    };
    let y = bounds
        .y
        .saturating_add(bounds.height.saturating_sub(height) / 2);
    Some(Rect {
        x,
        y,
        width,
        height,
    })
}

/// Paints an unforgeable remote origin pill badge inside `bounds` and returns
/// its painted buffer-pixel rectangle.
#[allow(
    dead_code,
    clippy::too_many_arguments,
    reason = "remote origin pill painter keeps geometry, palette, and text cache explicit"
)]
pub(crate) fn paint_remote_origin_pill(
    cache: &mut SessionPickerTextCache,
    context: &RenderContext,
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    bounds: Rect,
    scale_120: u32,
    renderer_generation: u64,
    palette: RemoteOriginPillPalette,
    pill: RemoteOriginPill<'_>,
    right_aligned: bool,
) -> Result<Option<Rect>> {
    if scale_120 == 0 || bounds.width == 0 || bounds.height == 0 {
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
    let style = if pill.active {
        ChromeTextStyle::Bold
    } else {
        ChromeTextStyle::Regular
    };
    let cell = painter.cell(style)?;
    let label = sanitize_profile_name(pill.profile);
    let Some(rect) = remote_origin_pill_layout(bounds, &label, cell, scale_120, right_aligned)
    else {
        painter.finish();
        return Ok(None);
    };
    let border = painter.border();
    let pad_x = painter.scaled(PILL_PAD_X);
    let (fill, text_color, border_color) = if pill.reconnecting {
        (
            palette.reconnecting_fill,
            palette.reconnecting_text,
            palette.reconnecting_border,
        )
    } else {
        (palette.fill, palette.text, palette.border)
    };
    painter.fill(rect, opaque(fill));
    paint_outline(&mut painter, rect, border, border_color);

    let text_x = rect.x.saturating_add(border).saturating_add(pad_x);
    let text_right = rect
        .x
        .saturating_add(rect.width)
        .saturating_sub(border)
        .saturating_sub(pad_x)
        .max(text_x);
    painter.text(
        &label,
        style,
        Rect {
            x: text_x,
            y: rect.y,
            width: text_right.saturating_sub(text_x),
            height: rect.height,
        },
        PickerTextAlignment::Center,
        text_color,
    )?;
    painter.finish();
    Ok(Some(rect))
}

#[cfg(test)]
mod tests {
    use crate::{
        color::{TEXT_MIN_CONTRAST, contrast_ratio},
        config::ResolvedTheme,
    };

    use super::{super::picker::session_picker_palette, *};

    #[test]
    fn floating_pane_frame_paints_shadow_and_border_without_clobbering_content() {
        let panel = Rect {
            x: 20,
            y: 20,
            width: 320,
            height: 200,
        };
        let layout = floating_pane_layout(panel, 120).expect("valid floating pane");
        assert!(layout.content.x > layout.panel.x);
        assert!(layout.content.y > layout.panel.y);
        assert!(layout.outer_bounds.width > layout.panel.width);
        assert!(layout.outer_bounds.height > layout.panel.height);

        let width = 380_u32;
        let height = 260_u32;
        let mut canvas = vec![0_u8; usize::try_from(width * height * 4).unwrap()];
        // Stamp sentinel pixels across the entire `layout.content` rectangle (including its top
        // row directly beneath the frame title/right label) to prove the frame never overlaps it.
        let sentinel = [0x11, 0x22, 0x33, 0xff];
        for y in layout.content.y..(layout.content.y + layout.content.height) {
            for x in layout.content.x..(layout.content.x + layout.content.width) {
                let idx = (usize::try_from(y).unwrap() * usize::try_from(width).unwrap()
                    + usize::try_from(x).unwrap())
                    * 4;
                canvas[idx..idx + 4].copy_from_slice(&sentinel);
            }
        }

        let mut cache = SessionPickerTextCache::default();
        let context = RenderContext::new(u16::MAX);
        let palette = session_picker_palette(ResolvedTheme::default());
        let painted = paint_floating_pane_frame(
            &mut cache,
            &context,
            &mut canvas,
            width,
            height,
            panel,
            120,
            1,
            palette,
            FloatingPaneFrame {
                title: "scratchpad",
                focused: true,
                right_label: Some("local"),
                legend: &[("esc", "hide")],
            },
        )
        .unwrap()
        .expect("frame painted");
        assert_eq!(painted, layout);
        for y in layout.content.y..(layout.content.y + layout.content.height) {
            for x in layout.content.x..(layout.content.x + layout.content.width) {
                let idx = (usize::try_from(y).unwrap() * usize::try_from(width).unwrap()
                    + usize::try_from(x).unwrap())
                    * 4;
                assert_eq!(
                    &canvas[idx..idx + 4],
                    &sentinel,
                    "floating pane frame must not overwrite inner terminal content at ({x}, {y})"
                );
            }
        }
        // Drop shadow outside bottom-right edge must have non-zero alpha.
        let sx = usize::try_from(panel.x + panel.width + 2).unwrap();
        let sy = usize::try_from(panel.y + panel.height + 2).unwrap();
        let sidx = (sy * usize::try_from(width).unwrap() + sx) * 4;
        assert!(canvas[sidx + 3] > 0, "drop shadow painted outside panel");
    }

    #[test]
    fn remote_origin_pill_enforces_contrast_sanitization_and_alignment() {
        let dark = ResolvedTheme::default().roles;
        let mut light = dark;
        light.surface = 0x00f4_f6f8;
        light.surface_raised = 0x00ff_ffff;
        light.remote_marker = 0x0078_39d6;
        light.warning = 0x00c2_7a00;
        for roles in [dark, light] {
            let palette = RemoteOriginPillPalette::from_roles(roles);
            assert!(contrast_ratio(palette.text, palette.fill) >= TEXT_MIN_CONTRAST);
            assert!(
                contrast_ratio(palette.reconnecting_text, palette.reconnecting_fill)
                    >= TEXT_MIN_CONTRAST
            );
        }

        let bounds = Rect {
            x: 10,
            y: 4,
            width: 240,
            height: 28,
        };
        let mut canvas = vec![0_u8; 260 * 40 * 4];
        let mut cache = SessionPickerTextCache::default();
        let context = RenderContext::new(u16::MAX);
        let palette = RemoteOriginPillPalette::from_roles(ResolvedTheme::default().roles);

        let left_rect = paint_remote_origin_pill(
            &mut cache,
            &context,
            &mut canvas,
            260,
            40,
            bounds,
            120,
            1,
            palette,
            RemoteOriginPill {
                profile: "prod-eu\x1b[31m",
                active: true,
                reconnecting: false,
            },
            false,
        )
        .unwrap()
        .expect("left pill painted");
        assert_eq!(left_rect.x, bounds.x);

        let right_rect = paint_remote_origin_pill(
            &mut cache,
            &context,
            &mut canvas,
            260,
            40,
            bounds,
            120,
            1,
            palette,
            RemoteOriginPill {
                profile: "\x07\n",
                active: false,
                reconnecting: true,
            },
            true,
        )
        .unwrap()
        .expect("fallback pill painted");
        assert_eq!(right_rect.x + right_rect.width, bounds.x + bounds.width);
    }
}
