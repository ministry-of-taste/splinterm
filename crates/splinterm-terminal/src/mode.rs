//! Terminal modes owned by the renderer-independent kernel.
//!
//! Derived from Foot 1.27.0 `terminal.h` and DEC mode handling in `csi.c` at
//! commit `3c5b584b0eafa772eb4376fb6eaf6643399e190e`.

use serde::{Deserialize, Serialize};

/// Currently selected screen buffer.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveScreen {
    /// Normal screen with scrollback.
    #[default]
    Normal,
    /// Alternate screen without persistent scrollback.
    Alternate,
}

/// Mouse reporting trigger mode.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseTracking {
    #[default]
    None,
    Normal,
    Button,
    Any,
}

/// Core ANSI and DEC modes needed by terminal output and future input encoding.
#[allow(
    clippy::struct_excessive_bools,
    reason = "these independent DEC and ANSI modes mirror terminal protocol state"
)]
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalModes {
    pub insert: bool,
    pub origin: bool,
    pub auto_margin: bool,
    pub reverse_wrap: bool,
    pub application_cursor: bool,
    pub application_keypad: bool,
    /// Active screen's Kitty progressive keyboard enhancement flags.
    #[serde(default, skip_serializing_if = "keyboard_disabled")]
    pub kitty_keyboard: u8,
    pub reverse_video: bool,
    pub cursor_visible: bool,
    pub cursor_blink: bool,
    pub focus_reporting: bool,
    pub bracketed_paste: bool,
    pub mouse_tracking: MouseTracking,
    pub sgr_mouse: bool,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip predicate receives a reference"
)]
fn keyboard_disabled(flags: &u8) -> bool {
    *flags == 0
}

impl Default for TerminalModes {
    fn default() -> Self {
        Self {
            insert: false,
            origin: false,
            auto_margin: true,
            reverse_wrap: false,
            application_cursor: false,
            application_keypad: false,
            kitty_keyboard: 0,
            reverse_video: false,
            cursor_visible: true,
            cursor_blink: true,
            focus_reporting: false,
            bracketed_paste: false,
            mouse_tracking: MouseTracking::None,
            sgr_mouse: false,
        }
    }
}
