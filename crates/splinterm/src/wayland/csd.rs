//! Minimal trusted GNOME/Mutter CSD titlebar fallback and declarative status bar.
//!
//! When a Wayland compositor declines `xdg-decoration-unstable-v1` (such as
//! GNOME/Mutter), `WindowConfigure::decoration_mode` reports `DecorationMode::Client`.
//! This module provides a compact, trusted titlebar with interactive drag-move,
//! double-click maximize toggle, and a close button so the Window stays usable
//! without adding any external decoration library.
//!
//! It also lays out and paints the optional `[status]` bar rendered through
//! [`crate::chrome_template::ChromeTemplate`] while keeping remote origin chrome
//! unforgeable.

use std::time::Instant;

use anyhow::Result;
use smithay_client_toolkit::shell::xdg::window::DecorationMode;

use crate::{
    chrome_template::{
        ChromeTemplate, DEFAULT_STATUS_LEFT_TEMPLATE, DEFAULT_STATUS_RIGHT_TEMPLATE,
        TemplateContext,
    },
    config::{ResolvedTheme, StatusBarConfig, StatusBarPosition},
    geometry::{Rect, logical_extent_to_buffer},
    renderer::{ChromeSource, ChromeText, ChromeTextStyle, RenderContext, fill_rect},
};

/// Logical height of the minimal trusted CSD titlebar fallback.
pub(super) const CSD_TITLEBAR_LOGICAL_HEIGHT: u32 = 28;
/// Logical height of the optional declarative status bar (`[status]`).
pub(super) const STATUS_BAR_LOGICAL_HEIGHT: u32 = 22;
/// Maximum interval between titlebar clicks to toggle maximize.
pub(super) const DOUBLE_CLICK_MILLIS: u128 = 400;

/// Whether the minimal trusted CSD titlebar should be shown for the compositor's
/// negotiated decoration mode and fullscreen state.
#[must_use]
pub(super) const fn csd_titlebar_visible(
    decoration_mode: DecorationMode,
    fullscreen: bool,
) -> bool {
    matches!(decoration_mode, DecorationMode::Client) && !fullscreen
}

/// Interactive hit targets inside the minimal CSD titlebar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CsdHitTarget {
    DragArea,
    CloseButton,
}

/// Logical geometry of the minimal CSD titlebar at the top of the Window.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CsdTitlebarLayout {
    pub(super) rect: Rect,
    pub(super) title_rect: Rect,
    pub(super) close_rect: Rect,
}

impl CsdTitlebarLayout {
    #[must_use]
    pub(super) fn compute(window_width: u32) -> Option<Self> {
        if window_width == 0 {
            return None;
        }
        let height = CSD_TITLEBAR_LOGICAL_HEIGHT;
        let close_width = height.min((window_width / 4).max(1));
        let inset = 10_u32.min(window_width / 8);
        let close_x = window_width.saturating_sub(close_width);
        let title_width = close_x.saturating_sub(inset.saturating_mul(2));
        Some(Self {
            rect: Rect {
                x: 0,
                y: 0,
                width: window_width,
                height,
            },
            title_rect: Rect {
                x: inset,
                y: 0,
                width: title_width,
                height,
            },
            close_rect: Rect {
                x: close_x,
                y: 0,
                width: close_width,
                height,
            },
        })
    }

    #[must_use]
    pub(super) fn hit_test(&self, position: (f64, f64)) -> Option<CsdHitTarget> {
        if !contains(self.rect, position) {
            return None;
        }
        if contains(self.close_rect, position) {
            Some(CsdHitTarget::CloseButton)
        } else {
            Some(CsdHitTarget::DragArea)
        }
    }
}

/// State tracked for the minimal CSD titlebar fallback.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Default)]
pub(super) struct CsdState {
    pub(super) active: bool,
    pub(super) maximized: bool,
    pub(super) fullscreen: bool,
    pub(super) close_pressed: bool,
    pub(super) last_drag_click: Option<Instant>,
}

impl CsdState {
    /// Updates CSD visibility from a Wayland `xdg_toplevel` configure event.
    /// Returns `true` when the reserved titlebar height changed.
    pub(super) fn apply_configure(
        &mut self,
        decoration_mode: DecorationMode,
        maximized: bool,
        fullscreen: bool,
    ) -> bool {
        let next_active = csd_titlebar_visible(decoration_mode, fullscreen);
        let changed = self.active != next_active;
        self.active = next_active;
        self.maximized = maximized;
        self.fullscreen = fullscreen;
        if !next_active {
            self.close_pressed = false;
            self.last_drag_click = None;
        }
        changed
    }

    pub(super) fn titlebar_layout(&self, window_width: u32) -> Option<CsdTitlebarLayout> {
        self.active
            .then(|| CsdTitlebarLayout::compute(window_width))
            .flatten()
    }

    #[must_use]
    pub(super) const fn titlebar_height(&self) -> u32 {
        if self.active {
            CSD_TITLEBAR_LOGICAL_HEIGHT
        } else {
            0
        }
    }

    /// Records a drag-area press and returns `true` if it forms a double-click.
    pub(super) fn note_drag_click(&mut self, now: Instant) -> bool {
        let is_double = self.last_drag_click.is_some_and(|prev| {
            now.saturating_duration_since(prev).as_millis() <= DOUBLE_CLICK_MILLIS
        });
        self.last_drag_click = if is_double { None } else { Some(now) };
        is_double
    }
}

fn contains(rect: Rect, position: (f64, f64)) -> bool {
    if !position.0.is_finite() || !position.1.is_finite() {
        return false;
    }
    let x = f64::from(rect.x);
    let y = f64::from(rect.y);
    position.0 >= x
        && position.1 >= y
        && position.0 < x + f64::from(rect.width)
        && position.1 < y + f64::from(rect.height)
}

const fn opaque_rgba(color: u32) -> [u8; 4] {
    [
        ((color >> 16) & 0xff) as u8,
        ((color >> 8) & 0xff) as u8,
        (color & 0xff) as u8,
        u8::MAX,
    ]
}

fn buffer_rect(rect: Rect, scale_120: u32) -> Result<Rect> {
    Ok(Rect {
        x: logical_extent_to_buffer(rect.x, scale_120)?,
        y: logical_extent_to_buffer(rect.y, scale_120)?,
        width: logical_extent_to_buffer(rect.width, scale_120)?,
        height: logical_extent_to_buffer(rect.height, scale_120)?,
    })
}

/// Paints the minimal trusted CSD titlebar into the ARGB8888 canvas.
#[allow(
    clippy::too_many_arguments,
    reason = "CSD painter keeps layout, title, focus, and render context explicit"
)]
pub(super) fn paint_csd_titlebar(
    canvas: &mut [u8],
    width: u32,
    height: u32,
    layout: CsdTitlebarLayout,
    scale_120: u32,
    theme: ResolvedTheme,
    focused: bool,
    title: &str,
    context: &RenderContext,
) -> Result<()> {
    let bar = buffer_rect(layout.rect, scale_120)?;
    let border = logical_extent_to_buffer(1, scale_120)?.max(1);
    let bg = if focused {
        theme.roles.surface_raised
    } else {
        theme.roles.surface
    };
    let fg = if focused {
        theme.roles.text
    } else {
        theme.roles.text_muted
    };
    fill_rect(
        canvas,
        width,
        height,
        (
            i32::try_from(bar.x).unwrap_or(i32::MAX),
            i32::try_from(bar.y).unwrap_or(i32::MAX),
            bar.width,
            bar.height,
        ),
        opaque_rgba(bg),
    );
    fill_rect(
        canvas,
        width,
        height,
        (
            i32::try_from(bar.x).unwrap_or(i32::MAX),
            i32::try_from(bar.y.saturating_add(bar.height.saturating_sub(border)))
                .unwrap_or(i32::MAX),
            bar.width,
            border.min(bar.height),
        ),
        opaque_rgba(theme.roles.divider),
    );
    let max_cell = bar
        .height
        .saturating_sub(border.saturating_mul(2))
        .min(crate::renderer::chrome_maximum_cell_height(scale_120));
    let sanitized_title: String = title
        .chars()
        .filter(|ch| !ch.is_control())
        .take(96)
        .collect();
    if !sanitized_title.is_empty() && layout.title_rect.width > 0 {
        let title_rect = buffer_rect(layout.title_rect, scale_120)?;
        let style = if focused {
            ChromeTextStyle::Bold
        } else {
            ChromeTextStyle::Regular
        };
        if let Ok(text) = ChromeText::load_source_styled_within(
            &ChromeSource::from(sanitized_title),
            scale_120,
            style,
            context,
            max_cell,
        ) {
            let y = title_rect
                .y
                .saturating_add(title_rect.height.saturating_sub(text.pixel_height()) / 2);
            text.paint(canvas, width, height, (title_rect.x, y), title_rect, fg);
        }
    }
    let close_rect = buffer_rect(layout.close_rect, scale_120)?;
    if let Ok(close_glyph) = ChromeText::load_source_styled_within(
        &ChromeSource::from("×"),
        scale_120,
        ChromeTextStyle::Bold,
        context,
        max_cell,
    ) {
        let x = close_rect
            .x
            .saturating_add(close_rect.width.saturating_sub(close_glyph.pixel_width()) / 2);
        let y = close_rect
            .y
            .saturating_add(close_rect.height.saturating_sub(close_glyph.pixel_height()) / 2);
        close_glyph.paint(canvas, width, height, (x, y), close_rect, fg);
    }
    Ok(())
}

/// Resolved logical rectangle for the optional `[status]` bar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct StatusBarLayout {
    pub(super) rect: Rect,
    pub(super) position: StatusBarPosition,
}

impl StatusBarLayout {
    /// Computes the status bar rectangle given the Window dimensions and top
    /// chrome offset (`csd_height + tab_strip_height`).
    #[must_use]
    pub(super) fn compute(
        config: &StatusBarConfig,
        window_width: u32,
        window_height: u32,
        top_chrome_height: u32,
    ) -> Option<Self> {
        if !config.enabled || window_width == 0 {
            return None;
        }
        let remaining = window_height.saturating_sub(top_chrome_height);
        if remaining <= STATUS_BAR_LOGICAL_HEIGHT {
            return None;
        }
        let y = match config.position {
            StatusBarPosition::Top => top_chrome_height,
            StatusBarPosition::Bottom => window_height.saturating_sub(STATUS_BAR_LOGICAL_HEIGHT),
        };
        Some(Self {
            rect: Rect {
                x: 0,
                y,
                width: window_width,
                height: STATUS_BAR_LOGICAL_HEIGHT,
            },
            position: config.position,
        })
    }
}

/// Evaluates the left, center, and right declarative status bar templates.
#[must_use]
pub(super) fn render_status_segments(
    config: &StatusBarConfig,
    context: &TemplateContext<'_>,
) -> (String, String, String) {
    let left = config.left.as_ref().map_or_else(
        || {
            ChromeTemplate::parse(DEFAULT_STATUS_LEFT_TEMPLATE)
                .map(|tpl| tpl.render(context))
                .unwrap_or_default()
        },
        |tpl| tpl.render(context),
    );
    let center = config
        .center
        .as_ref()
        .map(|tpl| tpl.render(context))
        .unwrap_or_default();
    let right = config.right.as_ref().map_or_else(
        || {
            ChromeTemplate::parse(DEFAULT_STATUS_RIGHT_TEMPLATE)
                .map(|tpl| tpl.render(context))
                .unwrap_or_default()
        },
        |tpl| tpl.render(context),
    );
    (left, center, right)
}

/// Paints the optional `[status]` bar into the ARGB8888 canvas.
#[allow(
    clippy::too_many_arguments,
    reason = "status bar painter keeps layout, templates, theme, and render context explicit"
)]
pub(super) fn paint_status_bar(
    canvas: &mut [u8],
    width: u32,
    height: u32,
    layout: StatusBarLayout,
    scale_120: u32,
    theme: ResolvedTheme,
    config: &StatusBarConfig,
    template_ctx: &TemplateContext<'_>,
    render_ctx: &RenderContext,
) -> Result<()> {
    let bar = buffer_rect(layout.rect, scale_120)?;
    let border = logical_extent_to_buffer(1, scale_120)?.max(1);
    fill_rect(
        canvas,
        width,
        height,
        (
            i32::try_from(bar.x).unwrap_or(i32::MAX),
            i32::try_from(bar.y).unwrap_or(i32::MAX),
            bar.width,
            bar.height,
        ),
        opaque_rgba(theme.roles.surface),
    );
    let border_y = match layout.position {
        StatusBarPosition::Top => bar.y.saturating_add(bar.height.saturating_sub(border)),
        StatusBarPosition::Bottom => bar.y,
    };
    fill_rect(
        canvas,
        width,
        height,
        (
            i32::try_from(bar.x).unwrap_or(i32::MAX),
            i32::try_from(border_y).unwrap_or(i32::MAX),
            bar.width,
            border.min(bar.height),
        ),
        opaque_rgba(theme.roles.divider),
    );

    let (left, center, right) = render_status_segments(config, template_ctx);
    let pad = logical_extent_to_buffer(8, scale_120)?;
    let inner_x = bar.x.saturating_add(pad);
    let inner_w = bar.width.saturating_sub(pad.saturating_mul(2));
    if inner_w == 0 {
        return Ok(());
    }
    let inner = Rect {
        x: inner_x,
        y: bar.y,
        width: inner_w,
        height: bar.height,
    };
    let max_cell = bar
        .height
        .saturating_sub(border.saturating_mul(2))
        .min(crate::renderer::chrome_maximum_cell_height(scale_120));

    let load = |value: &str| -> Option<ChromeText> {
        if value.is_empty() {
            return None;
        }
        ChromeText::load_source_styled_within(
            &ChromeSource::from(value.to_owned()),
            scale_120,
            ChromeTextStyle::Regular,
            render_ctx,
            max_cell,
        )
        .ok()
    };

    if let Some(text) = load(&left) {
        let y = inner
            .y
            .saturating_add(inner.height.saturating_sub(text.pixel_height()) / 2);
        text.paint(canvas, width, height, (inner.x, y), inner, theme.roles.text);
    }
    if let Some(text) = load(&center) {
        let x = inner
            .x
            .saturating_add(inner.width.saturating_sub(text.pixel_width()) / 2);
        let y = inner
            .y
            .saturating_add(inner.height.saturating_sub(text.pixel_height()) / 2);
        text.paint(canvas, width, height, (x, y), inner, theme.roles.text_muted);
    }
    if let Some(text) = load(&right) {
        let x = inner
            .x
            .saturating_add(inner.width.saturating_sub(text.pixel_width()));
        let y = inner
            .y
            .saturating_add(inner.height.saturating_sub(text.pixel_height()) / 2);
        text.paint(canvas, width, height, (x, y), inner, theme.roles.text_muted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csd_fallback_activates_only_on_client_decoration_mode_when_not_fullscreen() {
        let mut csd = CsdState::default();
        assert!(!csd.active);
        assert_eq!(csd.titlebar_height(), 0);

        // Compositor supports xdg-decoration SSD (Hyprland/Sway/Niri/KDE).
        assert!(!csd.apply_configure(DecorationMode::Server, false, false));
        assert!(!csd.active);
        assert_eq!(csd.titlebar_height(), 0);

        // Compositor declines xdg-decoration (GNOME/Mutter) -> CSD fallback engages.
        assert!(csd.apply_configure(DecorationMode::Client, false, false));
        assert!(csd.active);
        assert_eq!(csd.titlebar_height(), CSD_TITLEBAR_LOGICAL_HEIGHT);

        // Fullscreen hides CSD titlebar even under Client decoration mode.
        assert!(csd.apply_configure(DecorationMode::Client, false, true));
        assert!(!csd.active);
        assert_eq!(csd.titlebar_height(), 0);

        // Leaving fullscreen restores CSD titlebar.
        assert!(csd.apply_configure(DecorationMode::Client, false, false));
        assert!(csd.active);
    }

    #[test]
    fn csd_titlebar_hit_test_distinguishes_drag_area_close_button_and_outside() {
        let layout = CsdTitlebarLayout::compute(400).unwrap();
        assert_eq!(layout.hit_test((20.0, 10.0)), Some(CsdHitTarget::DragArea));
        assert_eq!(
            layout.hit_test((390.0, 10.0)),
            Some(CsdHitTarget::CloseButton)
        );
        assert_eq!(layout.hit_test((20.0, 40.0)), None);
    }

    #[test]
    fn status_bar_layout_and_templates_respect_position_and_tokens() {
        let mut cfg = StatusBarConfig {
            enabled: true,
            position: StatusBarPosition::Bottom,
            left: Some(ChromeTemplate::parse("{lair}/{dojo}").unwrap()),
            center: Some(ChromeTemplate::parse("{?sync}SYNC{/sync}").unwrap()),
            right: Some(ChromeTemplate::parse("{cwd_short}").unwrap()),
        };
        let bottom = StatusBarLayout::compute(&cfg, 800, 600, 26).unwrap();
        assert_eq!(bottom.rect.y, 600 - STATUS_BAR_LOGICAL_HEIGHT);

        cfg.position = StatusBarPosition::Top;
        let top = StatusBarLayout::compute(&cfg, 800, 600, 26).unwrap();
        assert_eq!(top.rect.y, 26);

        let ctx = TemplateContext {
            lair: "work",
            dojo: "dev",
            cwd: "/home/user/projects/splinterm",
            sync: true,
            ..TemplateContext::default()
        };
        let (left, center, right) = render_status_segments(&cfg, &ctx);
        assert_eq!(left, "work/dev");
        assert_eq!(center, "SYNC");
        assert_eq!(right, "/h/u/p/splinterm");
    }
}
