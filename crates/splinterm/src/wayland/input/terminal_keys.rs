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
    held: HashMap<u32, Vec<Press>>,
    modifiers: HashMap<u32, u8>,
}

pub(in crate::wayland) struct Target<'a> {
    pub(in crate::wayland) commands: &'a Sender<WindowCommand>,
    pub(in crate::wayland) generation: u64,
    pub(in crate::wayland) modes: TerminalInputModes,
}

/// Only these events can be synchronized. Pointer reports, pastes and
/// synthetic focus events are always addressed to a single channel.
#[derive(Clone, Copy)]
pub(in crate::wayland) enum KeyboardInput<'a> {
    Key(&'a KeyEvent, Kind, Option<&'a str>),
    Commit(&'a str),
    Prefix,
}

impl KeyboardInput<'_> {
    pub(in crate::wayland) fn encode(
        self,
        keys: &mut TerminalKeys,
        mods: Modifiers,
        target: &Target<'_>,
    ) -> Option<Vec<u8>> {
        match self {
            Self::Key(event, kind, text) => keys.encode(event, kind, text, mods, target),
            Self::Commit(text) => {
                super::kitty::commit(text.to_owned(), target.modes.kitty_keyboard)
            }
            Self::Prefix => Some(vec![0]),
        }
    }

    /// Drops held-key ownership after a failed terminal-input delivery without
    /// forgetting the key's physical modifier bit while the key remains pressed.
    pub(in crate::wayland) fn forget_held(self, keys: &mut TerminalKeys) {
        if let Self::Key(event, ..) = self {
            keys.forget_held(event.raw_code);
        }
    }

    /// Reserve every destination before delivering any part of the event.
    /// A full or retired channel cannot leave half a typed command queued.
    pub(in crate::wayland) fn broadcast(
        self,
        keys: &mut TerminalKeys,
        mods: Modifiers,
        targets: &[Target<'_>],
    ) -> bool {
        let mut pending = Vec::with_capacity(targets.len());
        for target in targets {
            if let Some(bytes) = self.encode(keys, mods, target) {
                let Ok(permit) = target.commands.try_reserve() else {
                    self.forget_held(keys);
                    return false;
                };
                pending.push((permit, bytes));
            }
        }
        for (permit, bytes) in pending {
            permit.send(WindowCommand::SynchronizedInput(bytes));
        }
        true
    }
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

    /// Drops held press records for `raw` without forgetting physical modifier
    /// state that remains active until Wayland reports key release.
    pub(in crate::wayland) fn forget_held(&mut self, raw: u32) {
        self.held.remove(&raw);
    }

    /// End key ownership on a background tile before the user switches
    /// synchronization off. The physical release still belongs to the focused
    /// tile. Never send text or replay a press across a change of controller.
    pub(in crate::wayland) fn settle_receiver(
        &mut self,
        mods: Modifiers,
        target: &Target<'_>,
    ) -> bool {
        let mut releases = Vec::new();
        self.held.retain(|raw, presses| {
            if let Some(index) = presses.iter().position(|press| press.matches(target)) {
                let held = presses.swap_remove(index);
                if held.release {
                    let mask = self
                        .modifiers
                        .iter()
                        .filter(|(other, _)| *other != raw)
                        .fold(0, |bits, (_, bit)| bits | bit);
                    if let Some(encoded) =
                        held.key
                            .encode(None, mods, target.modes, Kind::Release, mask)
                    {
                        releases.extend(encoded.bytes);
                    }
                }
            }
            !presses.is_empty()
        });
        releases.is_empty()
            || target
                .commands
                .try_send(WindowCommand::SynchronizedInput(releases))
                .is_ok()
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
                let held = self
                    .held
                    .get(&raw)?
                    .iter()
                    .find(|press| press.matches(target))?;
                // XKB can change the symbol while a key repeats.
                held.key.repeated(event.keysym)
            }
            Kind::Release => {
                self.modifiers.remove(&raw);
                let presses = self.held.get_mut(&raw)?;
                let index = presses.iter().position(|press| press.matches(target))?;
                let held = presses.swap_remove(index);
                if !held.release {
                    return None;
                }
                held.key
            }
        };
        let mask = self.modifiers.values().fold(0, |bits, &bit| bits | bit);
        let encoded = key.encode(utf8, mods, target.modes, kind, mask)?;
        if kind == Kind::Press {
            let presses = self.held.entry(raw).or_default();
            presses.retain(|press| !press.matches(target));
            presses.push(Press {
                commands: target.commands.downgrade(),
                generation: target.generation,
                flags: target.modes.kitty_keyboard,
                key,
                release: encoded.release,
            });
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
    fn synchronized_keys_and_ime_use_each_tiles_encoding_but_mouse_and_wheel_stay_local() {
        use crate::wayland::{
            CellPosition, MouseAction, mouse_report, queue_terminal_input, sync_input,
        };
        use splinterm_core::SplintId;
        let (first, mut plain) = channel(8);
        let (second, mut kitty) = channel(8);
        let (third, mut observer) = channel(8);
        let ids = [SplintId::new(), SplintId::new(), SplintId::new()];
        let controlled = sync_input::broadcast_targets(
            true,
            false,
            &[(ids[0], true), (ids[1], true), (ids[2], false)],
        );
        let targets: Vec<_> = ids
            .into_iter()
            .zip([(&first, 0), (&second, 26), (&third, 26)])
            .filter(|(id, _)| controlled.contains(id))
            .map(|(_, (commands, flags))| Target {
                commands,
                generation: 1,
                modes: modes(flags),
            })
            .collect();
        let mut keys = TerminalKeys::default();
        let mods = Modifiers::default();
        let a = event(30, Keysym::a);
        let enter = event(28, Keysym::Return);
        for input in [
            KeyboardInput::Key(&a, Kind::Press, Some("a")),
            KeyboardInput::Key(&a, Kind::Repeat, Some("a")),
            KeyboardInput::Key(&a, Kind::Release, None),
            KeyboardInput::Key(&enter, Kind::Press, Some("\r")),
            KeyboardInput::Key(&enter, Kind::Release, None),
            KeyboardInput::Commit("é"),
        ] {
            assert!(input.broadcast(&mut keys, mods, &targets));
        }
        for text in ["a", "a", "\r", "é"] {
            assert_eq!(
                plain.try_recv().unwrap(),
                WindowCommand::SynchronizedInput(text.as_bytes().to_vec())
            );
        }
        for text in [
            "\x1b[97;;97u",
            "\x1b[97;1:2;97u",
            "\x1b[97;1:3u",
            "\x1b[13u",
            "\x1b[13;1:3u",
            "\x1b[0;;233u",
        ] {
            assert_eq!(
                kitty.try_recv().unwrap(),
                WindowCommand::SynchronizedInput(text.as_bytes().to_vec())
            );
        }
        for action in [
            MouseAction::Press(0),
            MouseAction::Release(0),
            MouseAction::WheelDown,
        ] {
            let report =
                mouse_report(action, CellPosition { row: 2, column: 1 }, mods, true).unwrap();
            queue_terminal_input(
                Some(&first),
                &mut std::collections::VecDeque::new(),
                report.clone(),
            );
            assert_eq!(plain.try_recv().unwrap(), WindowCommand::Input(report));
        }
        assert!(plain.is_empty() && kitty.is_empty() && observer.try_recv().is_err());
    }

    #[test]
    fn switching_sync_off_releases_only_live_background_owners_and_stops_their_repeats() {
        let (first, mut focused) = channel(8);
        let (second, mut other) = channel(8);
        let (changed, mut retired) = channel(8);
        let mut targets = [&first, &second, &changed].map(|commands| Target {
            commands,
            generation: 1,
            modes: modes(26),
        });
        let mut keys = TerminalKeys::default();
        let mods = Modifiers::default();
        let a = event(30, Keysym::a);
        assert!(
            KeyboardInput::Key(&a, Kind::Press, Some("a")).broadcast(&mut keys, mods, &targets)
        );
        for rx in [&mut focused, &mut other, &mut retired] {
            assert_eq!(
                rx.try_recv().unwrap(),
                WindowCommand::SynchronizedInput(b"\x1b[97;;97u".to_vec())
            );
        }
        targets[2].generation += 1;
        for target in &targets[1..] {
            assert!(keys.settle_receiver(mods, target));
        }
        let release = WindowCommand::SynchronizedInput(b"\x1b[97;1:3u".to_vec());
        assert_eq!(other.try_recv().unwrap(), release);
        assert!(focused.is_empty() && retired.is_empty());
        // Even toggling back on before the physical key-up cannot leak repeats.
        assert!(
            KeyboardInput::Key(&a, Kind::Repeat, Some("a")).broadcast(&mut keys, mods, &targets)
        );
        assert!(KeyboardInput::Key(&a, Kind::Release, None).broadcast(&mut keys, mods, &targets));
        assert_eq!(
            focused.try_recv().unwrap(),
            WindowCommand::SynchronizedInput(b"\x1b[97;1:2;97u".to_vec())
        );
        assert_eq!(focused.try_recv().unwrap(), release);
        assert!(focused.is_empty() && other.is_empty() && retired.is_empty());
    }

    #[test]
    fn a_full_synchronized_target_drops_the_whole_press_and_its_repeat() {
        let (first, plain) = channel(1);
        let (second, mut kitty) = channel(1);
        second.try_send(WindowCommand::ReleaseControl).unwrap();
        let targets = [&first, &second].map(|commands| Target {
            commands,
            generation: 1,
            modes: modes(26),
        });
        let mut keys = TerminalKeys::default();
        let a = event(30, Keysym::a);
        let send = |keys: &mut TerminalKeys, kind| {
            KeyboardInput::Key(&a, kind, Some("a")).broadcast(keys, Modifiers::default(), &targets)
        };
        assert!(!send(&mut keys, Kind::Press));
        assert_eq!(kitty.try_recv().unwrap(), WindowCommand::ReleaseControl);
        assert!(send(&mut keys, Kind::Repeat));
        assert!(send(&mut keys, Kind::Release));
        assert!(plain.is_empty() && kitty.is_empty());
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

    #[test]
    fn failed_broadcast_drops_held_press_without_forgetting_physical_modifiers() {
        let (first_tx, _first_rx) = channel(4);
        let (second_tx, _second_rx) = channel(1);
        // Fill second_tx so broadcast reservation fails on the second target.
        second_tx
            .try_send(WindowCommand::SynchronizedInput(vec![b'z']))
            .unwrap();
        let targets = [
            Target {
                commands: &first_tx,
                generation: 1,
                modes: modes(31),
            },
            Target {
                commands: &second_tx,
                generation: 1,
                modes: modes(31),
            },
        ];
        let mut keys = TerminalKeys::default();
        let plain = Modifiers::default();
        let ctrl = Modifiers {
            ctrl: true,
            ..plain
        };
        let left_ctrl = event(29, Keysym::Control_L);
        let b = event(48, Keysym::b);
        keys.press(left_ctrl.raw_code, left_ctrl.keysym);
        // Failed broadcast of Left Control must not wipe its physical modifier bit.
        assert!(
            !KeyboardInput::Key(&left_ctrl, Kind::Press, None)
                .broadcast(&mut keys, plain, &targets,)
        );
        // Encoding `b` with `plain` modifiers relies solely on `keys.modifiers`
        // having retained raw=29 across the failed broadcast (`forget` would
        // drop raw=29 and emit `\x1b[98;;98u` instead of `\x1b[98;5u`).
        let encoded_with_plain = keys
            .encode(&b, Kind::Press, Some("b"), plain, &targets[0])
            .unwrap();
        assert_eq!(
            encoded_with_plain, b"\x1b[98;5u",
            "physical Ctrl modifier bit must remain tracked in keys.modifiers after failed broadcast"
        );
        assert!(
            keys.encode(&left_ctrl, Kind::Release, None, ctrl, &targets[0])
                .is_none(),
            "held press for failed broadcast was dropped"
        );
        // After physical release of Left Control, `plain` encoding no longer has Ctrl.
        let encoded_after_release = keys
            .encode(&b, Kind::Press, Some("b"), plain, &targets[0])
            .unwrap();
        assert_eq!(encoded_after_release, b"\x1b[98;;98u");
    }
}
