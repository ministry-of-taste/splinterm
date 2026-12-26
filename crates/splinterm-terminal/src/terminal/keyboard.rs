//! Kitty keyboard negotiation. Only the active flags are visible to clients.
//! <https://sw.kovidgoyal.net/kitty/keyboard-protocol/#progressive-enhancement>

use serde::{Deserialize, Serialize};

use super::{ActiveScreen, Params, Terminal, TerminalEvent};

const FLAGS: u8 = 0x1f;
const DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Stack {
    saved: [u8; DEPTH],
    len: usize,
}

impl Stack {
    fn valid(&self) -> bool {
        self.len <= DEPTH
            && self.saved[..self.len].iter().all(|&v| v <= FLAGS)
            && self.saved[self.len..].iter().all(|&v| v == 0)
    }

    fn push(&mut self, current: u8) {
        if self.len == DEPTH {
            self.saved.copy_within(1.., 0);
            self.len -= 1;
        }
        self.saved[self.len] = current;
        self.len += 1;
    }

    fn pop(&mut self, count: usize) -> u8 {
        // The parser masks the high bit of a numeric parameter. Even a
        // wrapped zero must consume a slot before we index a full stack.
        let count = count.max(1);
        let flags = self.len.checked_sub(count).map_or(0, |i| self.saved[i]);
        self.len = self.len.saturating_sub(count);
        self.saved[self.len..].fill(0);
        flags
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct History {
    active: Stack,
    // The alternate grid starts fresh each time it is entered.
    normal: Option<(Stack, u8)>,
}

impl History {
    pub(super) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub(super) fn valid(&self, screen: ActiveScreen, current: u8) -> bool {
        current <= FLAGS
            && self.active.valid()
            && self.normal.is_none_or(|(stack, flags)| {
                screen == ActiveScreen::Alternate && flags <= FLAGS && stack.valid()
            })
    }

    pub(super) fn enter_alternate(&mut self, current: &mut u8) {
        self.normal = Some((std::mem::take(&mut self.active), std::mem::take(current)));
    }

    pub(super) fn leave_alternate(&mut self, current: &mut u8) {
        (self.active, *current) = self.normal.take().unwrap_or_default();
    }
}

impl Terminal {
    pub(super) fn keyboard_mode(&mut self, prefix: u8, params: &Params) {
        if (0..params.count()).any(|i| params.get(i).subparam_count() != 0) {
            return;
        }
        let value = params.get(0).value(0, false);
        let flags = u8::try_from(value & u32::from(FLAGS)).expect("five bits");
        let current = self.modes.kitty_keyboard;
        match prefix {
            b'?' if params.count() == 0 => {
                self.push_event(TerminalEvent::PtyWrite(
                    format!("\x1b[?{current}u").into_bytes(),
                ));
            }
            b'>' if params.count() <= 1 => {
                self.keyboard.active.push(current);
                self.modes.kitty_keyboard = flags;
            }
            b'<' if params.count() <= 1 => {
                let count = params.get(0).value(1, true);
                self.modes.kitty_keyboard = self.keyboard.active.pop(count as usize);
            }
            b'=' if params.count() <= 2 => {
                self.modes.kitty_keyboard = match params.get(1).value(1, false) {
                    1 => flags,
                    2 => current | flags,
                    3 => current & !flags,
                    _ => current,
                };
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TerminalConfig, TerminalDamage};

    fn terminal() -> Terminal {
        Terminal::new(12, 3, TerminalConfig::default())
    }

    #[test]
    fn negotiation_is_streaming_and_does_not_consume_cursor_restore() {
        let mut term = terminal();
        term.advance(b"a\x1b[sbc\x1b[?u\x1b[c");
        let mut events = term.drain_events();
        assert_eq!(
            events.next(),
            Some(TerminalEvent::PtyWrite(b"\x1b[?0u".to_vec()))
        );
        assert!(
            matches!(events.next(), Some(TerminalEvent::PtyWrite(reply)) if reply.ends_with(b"c"))
        );
        drop(events);
        let before = term.revision();
        for byte in b"\x1b[>1u\x1b[=10;2u\x1b[=2;3u\x1b[?u" {
            term.advance(&[*byte]);
        }
        assert_eq!(term.modes().kitty_keyboard, 9);
        assert_eq!(
            term.drain_events().next(),
            Some(TerminalEvent::PtyWrite(b"\x1b[?9u".to_vec()))
        );
        assert!(
            term.updates_since(before)
                .unwrap()
                .updates()
                .any(|u| u.damage().any(|d| *d == TerminalDamage::Modes))
        );
        assert_eq!(term.grid().cursor().position().column, 3);
        term.advance(b"\x1b[u");
        assert_eq!(term.grid().cursor().position().column, 1);
        term.advance(b"\x1b[>u");
        assert_eq!(term.modes().kitty_keyboard, 0);
        term.advance(b"\x1b[<u");
        assert_eq!(term.modes().kitty_keyboard, 9);
        term.advance(b"\x1b[<u");
        assert_eq!(term.modes().kitty_keyboard, 0);
    }

    #[test]
    fn bounded_stack_evicts_oldest_and_ignores_malformed_requests() {
        let mut term = terminal();
        term.advance(b"\x1b[=255u");
        assert_eq!(term.modes().kitty_keyboard, 31);
        term.advance(b"\x1b[=3;4u\x1b[>1;2u\x1b[<1;1u\x1b[=8:5u\x1b[?1u");
        assert_eq!(term.modes().kitty_keyboard, 31);
        assert!(term.drain_events().next().is_none());
        for value in 1..=DEPTH + 1 {
            term.advance(format!("\x1b[>{value}u").as_bytes());
        }
        term.advance(format!("\x1b[<{DEPTH}u").as_bytes());
        assert_eq!(term.modes().kitty_keyboard, 1);
        for _ in 0..DEPTH {
            term.advance(b"\x1b[>5u");
        }
        term.advance(b"\x1b[<2147483648u");
        assert_eq!(term.modes().kitty_keyboard, 5);
        term.advance(b"\x1b[<99999999u");
        assert_eq!(term.modes().kitty_keyboard, 0);
    }

    #[test]
    fn screens_and_checkpoint_keep_independent_stacks_and_reset_clears_both() {
        let mut term = terminal();
        term.advance(b"\x1b[=3u\x1b[>4u\x1b[?1049h");
        assert_eq!(term.modes().kitty_keyboard, 0);
        term.advance(b"\x1b[=7u\x1b[>9u\x1b[?1049h\x1b[<");
        let checkpoint = term.encode_checkpoint().unwrap();
        let mut restored =
            Terminal::restore_checkpoint(&checkpoint, TerminalConfig::default()).unwrap();
        assert_eq!(restored.encode_checkpoint().unwrap(), checkpoint);
        assert_eq!(restored.modes().kitty_keyboard, 9);
        restored.advance(b"u");
        assert_eq!(restored.modes().kitty_keyboard, 7);
        restored.advance(b"\x1b[?1049l");
        assert_eq!(restored.modes().kitty_keyboard, 4);
        restored.advance(b"\x1b[<u");
        assert_eq!(restored.modes().kitty_keyboard, 3);
        restored.advance(b"\x1b[?1049h");
        assert_eq!(restored.modes().kitty_keyboard, 0);
        restored.advance(b"\x1b[>6u\x1bc\x1b[?1049l\x1b[<u");
        assert_eq!(restored.modes().kitty_keyboard, 0);
    }

    #[test]
    fn corrupted_checkpoint_depth_and_reserved_bits_are_rejected() {
        let mut history = History::default();
        history.active.len = usize::MAX;
        assert!(!history.valid(ActiveScreen::Normal, 0));
        history.active.len = 1;
        history.active.saved[0] = 32;
        assert!(!history.valid(ActiveScreen::Alternate, 0));
        assert!(!History::default().valid(ActiveScreen::Normal, 128));
        assert!(!History::default().valid(ActiveScreen::Normal, 32));
    }
}
