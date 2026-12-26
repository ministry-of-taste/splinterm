//! A key-up or repeat belongs to the same command channel and input generation
//! as its press. A held key must not prolong a controller's lifetime.

use std::collections::HashMap;

use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym, Modifiers};
use splinterm_protocol::TerminalInputModes;
use tokio::sync::mpsc::{Sender, WeakSender};

use super::kitty::{Key, Kind, Layout, modifier};
use crate::wayland::WindowCommand;

struct Press {
    commands: WeakSender<WindowCommand>,
    generation: u64,
    flags: u8,
    key: Key,
    release: bool,
}

#[derive(Default)]
pub(in crate::wayland) struct TerminalKeys {
    pub(in crate::wayland) layout: Layout,
    held: HashMap<u32, Press>,
    modifiers: HashMap<u32, u8>,
}

pub(in crate::wayland) struct Target<'a> {
    pub(in crate::wayland) commands: &'a Sender<WindowCommand>,
    pub(in crate::wayland) generation: u64,
    pub(in crate::wayland) modes: TerminalInputModes,
}

impl Press {
    fn matches(&self, target: &Target<'_>) -> bool {
        self.generation == target.generation
            && self.flags == target.modes.kitty_keyboard
            && self
                .commands
                .upgrade()
                .is_some_and(|c| c.same_channel(target.commands))
    }
}

impl TerminalKeys {
    pub(in crate::wayland) fn clear(&mut self) {
        self.held.clear();
        self.modifiers.clear();
    }

    pub(in crate::wayland) fn forget(&mut self, raw: u32) {
        self.held.remove(&raw);
        self.modifiers.remove(&raw);
    }

    // Keep the side-specific modifier state even if the Window consumes
    // the key. Wayland's modifier update follows the key event itself.
    pub(in crate::wayland) fn press(&mut self, raw: u32, sym: Keysym) {
        self.forget(raw);
        let bit = modifier(sym);
        if bit != 0 {
            self.modifiers.insert(raw, bit);
        }
    }

    pub(in crate::wayland) fn encode(
        &mut self,
        event: &KeyEvent,
        kind: Kind,
        utf8: Option<&str>,
        mods: Modifiers,
        target: &Target<'_>,
    ) -> Option<Vec<u8>> {
        let raw = event.raw_code;
        let key = match kind {
            Kind::Press => {
                if target.modes.kitty_keyboard == 0 {
                    Key::synthetic(event.keysym)
                } else {
                    self.layout.key(event)
                }
            }
            Kind::Repeat => {
                let held = self.held.get(&raw)?;
                if !held.matches(target) {
                    return None;
                }
                // XKB can change the symbol while a key repeats.
                held.key.repeated(event.keysym)
            }
            Kind::Release => {
                self.modifiers.remove(&raw);
                let held = self.held.remove(&raw)?;
                if !held.release || !held.matches(target) {
                    return None;
                }
                held.key
            }
        };
        let mask = self.modifiers.values().fold(0, |bits, &bit| bits | bit);
        let encoded = key.encode(utf8, mods, target.modes, kind, mask)?;
        if kind == Kind::Press {
            self.held.insert(
                raw,
                Press {
                    commands: target.commands.downgrade(),
                    generation: target.generation,
                    flags: target.modes.kitty_keyboard,
                    key,
                    release: encoded.release,
                },
            );
        }
        Some(encoded.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::input::kitty::modes;
    use tokio::sync::mpsc::channel;

    fn event(raw_code: u32, keysym: Keysym) -> KeyEvent {
        KeyEvent {
            raw_code,
            keysym,
            time: 0,
            utf8: None,
        }
    }

    #[test]
    fn only_presses_delivered_to_the_same_target_can_repeat_or_release() {
        let (first, _rx) = channel(1);
        let (other, _ry) = channel(1);
        let target = Target {
            commands: &first,
            generation: 7,
            modes: modes(3),
        };
        let mut keys = TerminalKeys::default();
        let event = event(71, Keysym::KP_7);
        let key = |keys: &mut TerminalKeys, kind, target: &Target<'_>| {
            keys.encode(&event, kind, None, Modifiers::default(), target)
        };
        keys.press(71, Keysym::KP_7);
        assert!(
            key(&mut keys, Kind::Release, &target).is_none(),
            "consumed shortcut"
        );
        assert_eq!(
            key(&mut keys, Kind::Press, &target).unwrap(),
            b"\x1b[57406u"
        );
        assert_eq!(
            key(&mut keys, Kind::Repeat, &target).unwrap(),
            b"\x1b[57406;1:2u"
        );
        assert_eq!(
            key(&mut keys, Kind::Release, &target).unwrap(),
            b"\x1b[57406;1:3u"
        );
        assert!(key(&mut keys, Kind::Release, &target).is_none());
        for changed in [
            Target {
                commands: &other,
                ..target
            },
            Target {
                generation: 8,
                ..target
            },
            Target {
                modes: modes(31),
                ..target
            },
        ] {
            key(&mut keys, Kind::Press, &target).unwrap();
            assert_eq!(first.strong_count(), 1);
            assert!(key(&mut keys, Kind::Repeat, &changed).is_none());
            assert!(key(&mut keys, Kind::Release, &changed).is_none());
        }
        key(&mut keys, Kind::Press, &target).unwrap();
        keys.clear();
        assert!(key(&mut keys, Kind::Repeat, &target).is_none());
        assert!(key(&mut keys, Kind::Release, &target).is_none());
    }

    #[test]
    fn releases_keep_the_pressed_key_and_account_for_both_sides_of_a_modifier() {
        let (commands, _rx) = channel(1);
        let target = Target {
            commands: &commands,
            generation: 1,
            modes: modes(31),
        };
        let mut keys = TerminalKeys::default();
        let plain = Modifiers::default();
        let ctrl = Modifiers {
            ctrl: true,
            ..plain
        };
        let left = event(29, Keysym::Control_L);
        let right = event(97, Keysym::Control_R);
        for ev in [&left, &right] {
            keys.press(ev.raw_code, ev.keysym);
            keys.encode(ev, Kind::Press, None, plain, &target).unwrap();
        }
        assert_eq!(
            keys.encode(&left, Kind::Release, None, ctrl, &target)
                .unwrap(),
            b"\x1b[57442;5:3u"
        );
        assert_eq!(
            keys.encode(&right, Kind::Release, None, ctrl, &target)
                .unwrap(),
            b"\x1b[57448;1:3u"
        );
        let a = event(30, Keysym::a);
        assert_eq!(
            keys.encode(&a, Kind::Press, Some("a"), plain, &target)
                .unwrap(),
            b"\x1b[97;;97u"
        );
        assert_eq!(
            keys.encode(&a, Kind::Repeat, Some("a"), plain, &target)
                .unwrap(),
            b"\x1b[97;1:2;97u"
        );
        let different = event(30, Keysym::A);
        assert_eq!(
            keys.encode(&different, Kind::Release, None, plain, &target)
                .unwrap(),
            b"\x1b[97;1:3u"
        );
    }

    #[test]
    fn plain_text_and_reset_keys_never_emit_stray_releases() {
        let (commands, _rx) = channel(1);
        let target = Target {
            commands: &commands,
            generation: 1,
            modes: modes(3),
        };
        let mut keys = TerminalKeys::default();
        for (sym, text) in [
            (Keysym::a, "a"),
            (Keysym::Tab, "\t"),
            (Keysym::Return, "\r"),
            (Keysym::BackSpace, "\x7f"),
        ] {
            let event = event(30, sym);
            let mods = Modifiers::default();
            assert_eq!(
                keys.encode(&event, Kind::Press, Some(text), mods, &target)
                    .unwrap(),
                text.as_bytes()
            );
            assert!(
                keys.encode(&event, Kind::Release, None, mods, &target)
                    .is_none()
            );
        }
    }
}
