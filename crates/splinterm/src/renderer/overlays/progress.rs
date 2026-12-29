//! OSC 9;4 progress bar painter for pane edges and tab indicators.

use crate::{geometry::Rect, theme::ChromeRoles};

use super::super::raster::{blend_rect, fill_rect};

/// Logical height of the thin progress strip at 1× scale.
const PROGRESS_BAR_HEIGHT_LOGICAL: u32 = 2;
/// Track alpha blended behind the progress fill so progress reads on any backdrop.
const PROGRESS_TRACK_ALPHA: u8 = 72;
/// Full animation period (in milliseconds) for the indeterminate sliding pulse.
const INDETERMINATE_PERIOD_MILLIS: u32 = 1_600;
/// Width of the indeterminate indicator as a percentage of the track width.
const INDETERMINATE_SEGMENT_PERCENT: u32 = 30;

/// Visual state matching OSC 9;4 progress reporting semantics.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui OSC 9;4 progress integration"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProgressBarState {
    Normal { percent: u8 },
    Error { percent: u8 },
    Indeterminate { phase_millis: u32 },
    Paused { percent: u8 },
}

/// Which edge of a pane or tab bounds the progress strip hugs.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui OSC 9;4 progress integration"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProgressBarEdge {
    Top,
    Bottom,
}

/// RGBA color palette for OSC 9;4 progress bars.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui OSC 9;4 progress integration"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProgressBarPalette {
    pub(crate) track: [u8; 4],
    pub(crate) normal: [u8; 4],
    pub(crate) error: [u8; 4],
    pub(crate) indeterminate: [u8; 4],
    pub(crate) paused: [u8; 4],
}

fn rgba_opaque(color: u32) -> [u8; 4] {
    let [_, red, green, blue] = color.to_be_bytes();
    [red, green, blue, u8::MAX]
}

fn rgba_alpha(color: u32, alpha: u8) -> [u8; 4] {
    let [_, red, green, blue] = color.to_be_bytes();
    [red, green, blue, alpha]
}

#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui OSC 9;4 progress integration"
)]
impl ProgressBarPalette {
    #[must_use]
    pub(crate) fn from_roles(roles: ChromeRoles) -> Self {
        Self {
            track: rgba_alpha(roles.divider, PROGRESS_TRACK_ALPHA),
            normal: rgba_opaque(roles.accent),
            error: rgba_opaque(roles.danger),
            indeterminate: rgba_opaque(roles.info),
            paused: rgba_opaque(roles.warning),
        }
    }
}

/// Computed buffer-pixel track and fill rectangles for a progress bar.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui OSC 9;4 progress integration"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProgressBarLayout {
    pub(crate) track: Rect,
    pub(crate) fill: Rect,
}

/// Pure deterministic layout for an OSC 9;4 progress bar inside `bounds`.
#[allow(
    dead_code,
    reason = "consumed by Wave 4A wayland-ui OSC 9;4 progress integration"
)]
#[must_use]
pub(crate) fn progress_bar_layout(
    bounds: Rect,
    edge: ProgressBarEdge,
    state: ProgressBarState,
    scale_120: u32,
) -> Option<ProgressBarLayout> {
    if scale_120 == 0 || bounds.width == 0 || bounds.height == 0 {
        return None;
    }
    let height = PROGRESS_BAR_HEIGHT_LOGICAL
        .saturating_mul(scale_120)
        .div_ceil(120)
        .max(PROGRESS_BAR_HEIGHT_LOGICAL)
        .min(bounds.height);
    let y = match edge {
        ProgressBarEdge::Top => bounds.y,
        ProgressBarEdge::Bottom => bounds
            .y
            .saturating_add(bounds.height.saturating_sub(height)),
    };
    let track = Rect {
        x: bounds.x,
        y,
        width: bounds.width,
        height,
    };
    let fill = match state {
        ProgressBarState::Normal { percent }
        | ProgressBarState::Error { percent }
        | ProgressBarState::Paused { percent } => {
            let clamped = u32::from(percent.min(100));
            let width = if clamped == 0 {
                0
            } else if clamped == 100 {
                track.width
            } else {
                u32::try_from((u64::from(track.width) * u64::from(clamped) + 50) / 100)
                    .unwrap_or(track.width)
                    .min(track.width)
            };
            Rect { width, ..track }
        }
        ProgressBarState::Indeterminate { phase_millis } => {
            let segment_width = u32::try_from(
                (u64::from(track.width) * u64::from(INDETERMINATE_SEGMENT_PERCENT)).div_ceil(100),
            )
            .unwrap_or(track.width)
            .max(1)
            .min(track.width);
            let travel = track.width.saturating_sub(segment_width);
            let half = INDETERMINATE_PERIOD_MILLIS / 2;
            let cycle = phase_millis % INDETERMINATE_PERIOD_MILLIS;
            let triangle = if cycle <= half {
                cycle
            } else {
                INDETERMINATE_PERIOD_MILLIS - cycle
            };
            let offset = if half == 0 {
                0
            } else {
                u32::try_from(u64::from(travel) * u64::from(triangle) / u64::from(half))
                    .unwrap_or(0)
                    .min(travel)
            };
            Rect {
                x: track.x.saturating_add(offset),
                width: segment_width,
                ..track
            }
        }
    };
    Some(ProgressBarLayout { track, fill })
}

fn rect_tuple(rect: Rect) -> (i32, i32, u32, u32) {
    (
        i32::try_from(rect.x).unwrap_or(i32::MAX),
        i32::try_from(rect.y).unwrap_or(i32::MAX),
        rect.width,
        rect.height,
    )
}

/// Paints an OSC 9;4 progress bar along the top or bottom edge of `bounds`.
/// Returns its painted layout (`track` is the exact damage rect).
#[allow(
    dead_code,
    clippy::too_many_arguments,
    reason = "progress bar painter keeps bounds, edge, state, scale, and palette explicit"
)]
pub(crate) fn paint_progress_bar(
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    bounds: Rect,
    edge: ProgressBarEdge,
    state: ProgressBarState,
    scale_120: u32,
    palette: ProgressBarPalette,
) -> Option<ProgressBarLayout> {
    let layout = progress_bar_layout(bounds, edge, state, scale_120)?;
    blend_rect(
        canvas,
        canvas_width,
        canvas_height,
        rect_tuple(layout.track),
        palette.track,
    );
    if layout.fill.width > 0 {
        let color = match state {
            ProgressBarState::Normal { .. } => palette.normal,
            ProgressBarState::Error { .. } => palette.error,
            ProgressBarState::Indeterminate { .. } => palette.indeterminate,
            ProgressBarState::Paused { .. } => palette.paused,
        };
        fill_rect(
            canvas,
            canvas_width,
            canvas_height,
            rect_tuple(layout.fill),
            color,
        );
    }
    Some(layout)
}

#[cfg(test)]
mod tests {
    use crate::config::ResolvedTheme;

    use super::*;

    #[test]
    fn progress_bar_layout_handles_all_states_edges_and_clamping() {
        let bounds = Rect {
            x: 10,
            y: 20,
            width: 100,
            height: 40,
        };
        let top = progress_bar_layout(
            bounds,
            ProgressBarEdge::Top,
            ProgressBarState::Normal { percent: 50 },
            120,
        )
        .unwrap();
        assert_eq!(
            top.track,
            Rect {
                x: 10,
                y: 20,
                width: 100,
                height: 2
            }
        );
        assert_eq!(
            top.fill,
            Rect {
                x: 10,
                y: 20,
                width: 50,
                height: 2
            }
        );

        let bottom = progress_bar_layout(
            bounds,
            ProgressBarEdge::Bottom,
            ProgressBarState::Error { percent: 250 },
            240,
        )
        .unwrap();
        assert_eq!(
            bottom.track,
            Rect {
                x: 10,
                y: 56,
                width: 100,
                height: 4
            }
        );
        assert_eq!(bottom.fill.width, 100);

        let zero = progress_bar_layout(
            bounds,
            ProgressBarEdge::Top,
            ProgressBarState::Paused { percent: 0 },
            120,
        )
        .unwrap();
        assert_eq!(zero.fill.width, 0);

        let start = progress_bar_layout(
            bounds,
            ProgressBarEdge::Top,
            ProgressBarState::Indeterminate { phase_millis: 0 },
            120,
        )
        .unwrap();
        let mid = progress_bar_layout(
            bounds,
            ProgressBarEdge::Top,
            ProgressBarState::Indeterminate { phase_millis: 800 },
            120,
        )
        .unwrap();
        assert_eq!(start.fill.x, 10);
        assert_eq!(start.fill.width, 30);
        assert_eq!(mid.fill.x, 80);
        assert_eq!(mid.fill.x + mid.fill.width, 110);

        assert!(
            progress_bar_layout(
                Rect { width: 0, ..bounds },
                ProgressBarEdge::Top,
                ProgressBarState::Normal { percent: 50 },
                120,
            )
            .is_none()
        );
    }

    #[test]
    fn paint_progress_bar_writes_distinct_state_colors_within_track() {
        let palette = ProgressBarPalette::from_roles(ResolvedTheme::default().roles);
        let bounds = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        };
        let pixel = |canvas: &[u8], x: usize, y: usize| {
            let idx = (y * 40 + x) * 4;
            [
                canvas[idx],
                canvas[idx + 1],
                canvas[idx + 2],
                canvas[idx + 3],
            ]
        };
        for (state, expected_rgba) in [
            (ProgressBarState::Normal { percent: 50 }, palette.normal),
            (ProgressBarState::Error { percent: 50 }, palette.error),
            (ProgressBarState::Paused { percent: 50 }, palette.paused),
            (
                ProgressBarState::Indeterminate { phase_millis: 0 },
                palette.indeterminate,
            ),
        ] {
            let mut canvas = vec![0_u8; 40 * 10 * 4];
            let layout = paint_progress_bar(
                &mut canvas,
                40,
                10,
                bounds,
                ProgressBarEdge::Bottom,
                state,
                120,
                palette,
            )
            .unwrap();
            assert_eq!(layout.track.y, 8);
            assert_eq!(
                pixel(&canvas, 0, 8),
                [
                    expected_rgba[2],
                    expected_rgba[1],
                    expected_rgba[0],
                    expected_rgba[3]
                ]
            );
            // Outside the progress track stays untouched.
            assert_eq!(pixel(&canvas, 0, 0), [0, 0, 0, 0]);
        }
    }
}
