//! Kitty progressive keyboard encoding. XKB supplies the unshifted and shifted
//! symbols of the selected layout. The raw Linux key identifies the PC-101 key.
//! <https://sw.kovidgoyal.net/kitty/keyboard-protocol/>

use std::fmt::Write;

use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym, Modifiers};
use splinterm_protocol::TerminalInputModes;
use xkbcommon::xkb;

use super::keyboard::legacy_input;

const DISAMBIGUATE: u8 = 1;
const EVENTS: u8 = 2;
const ALTERNATES: u8 = 4;
const ALL: u8 = 8;
const TEXT: u8 = 16;

const SHIFT: u8 = 1;
const LOCKS: u8 = 0xc0;
const SHORTCUT_MODS: u8 = !(SHIFT | LOCKS);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::wayland) enum Kind {
    Press,
    Repeat,
    Release,
}

#[derive(Default)]
pub(in crate::wayland) struct Layout {
    keymap: Option<xkb::Keymap>,
    pub(in crate::wayland) group: u32,
}

impl Layout {
    pub(in crate::wayland) fn replace(&mut self, text: String) {
        // SCTK exposes the compositor keymap only in this serialized form.
        self.keymap = xkb::Keymap::new_from_string(
            &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::COMPILE_NO_FLAGS,
        );
    }

    pub(in crate::wayland) fn key(&self, event: &KeyEvent) -> Key {
        let symbol = |level| {
            let map = self.keymap.as_ref()?;
            let code = xkb::Keycode::new(event.raw_code.checked_add(8)?);
            let [sym] = map.key_get_syms_by_level(code, self.group, level) else {
                return None;
            };
            sym.key_char().filter(|c| !c.is_control())
        };
        Key {
            sym: event.keysym,
            plain: symbol(0),
            shifted: symbol(1),
            base: pc101(event.raw_code),
        }
    }
}

fn pc101(code: u32) -> Option<char> {
    let (keys, start) = match code {
        2..=13 => ("1234567890-=", 2),
        16..=27 => ("qwertyuiop[]", 16),
        30..=41 => ("asdfghjkl;'\x60", 30),
        43..=53 => ("\\zxcvbnm,./", 43),
        _ => return None,
    };
    keys.chars().nth((code - start) as usize)
}

#[derive(Clone, Copy, Debug)]
pub(in crate::wayland) struct Key {
    sym: Keysym,
    plain: Option<char>,
    shifted: Option<char>,
    base: Option<char>,
}

#[derive(Clone, Copy)]
struct Code(u32, char);

fn function(sym: Keysym) -> Option<Code> {
    let raw = sym.raw();
    let number = match sym {
        Keysym::Escape => 27,
        Keysym::Return => 13,
        Keysym::Tab | Keysym::ISO_Left_Tab | Keysym::KP_Tab => 9,
        Keysym::BackSpace => 127,
        Keysym::Insert => return Some(Code(2, '~')),
        Keysym::Delete => return Some(Code(3, '~')),
        Keysym::Page_Up => return Some(Code(5, '~')),
        Keysym::Page_Down => return Some(Code(6, '~')),
        Keysym::Up => return Some(Code(1, 'A')),
        Keysym::Down => return Some(Code(1, 'B')),
        Keysym::Right => return Some(Code(1, 'C')),
        Keysym::Left => return Some(Code(1, 'D')),
        Keysym::KP_Begin | Keysym::Begin => return Some(Code(1, 'E')),
        Keysym::End => return Some(Code(1, 'F')),
        Keysym::Home => return Some(Code(1, 'H')),
        Keysym::F1 | Keysym::KP_F1 => return Some(Code(1, 'P')),
        Keysym::F2 | Keysym::KP_F2 => return Some(Code(1, 'Q')),
        // CSI R is a cursor position report.
        Keysym::F3 | Keysym::KP_F3 => return Some(Code(13, '~')),
        Keysym::F4 | Keysym::KP_F4 => return Some(Code(1, 'S')),
        _ if (Keysym::F5.raw()..=Keysym::F12.raw()).contains(&raw) => {
            let n = [15, 17, 18, 19, 20, 21, 23, 24][(raw - Keysym::F5.raw()) as usize];
            return Some(Code(n, '~'));
        }
        _ if (Keysym::F13.raw()..=Keysym::F35.raw()).contains(&raw) => {
            57376 + raw - Keysym::F13.raw()
        }
        Keysym::Caps_Lock => 57358,
        Keysym::Scroll_Lock => 57359,
        Keysym::Num_Lock => 57360,
        Keysym::Print | Keysym::Sys_Req => 57361,
        Keysym::Pause | Keysym::Break => 57362,
        Keysym::Menu => 57363,
        _ if (Keysym::KP_0.raw()..=Keysym::KP_9.raw()).contains(&raw) => {
            57399 + raw - Keysym::KP_0.raw()
        }
        Keysym::KP_Decimal => 57409,
        Keysym::KP_Divide => 57410,
        Keysym::KP_Multiply => 57411,
        Keysym::KP_Subtract => 57412,
        Keysym::KP_Add => 57413,
        Keysym::KP_Enter => 57414,
        Keysym::KP_Equal => 57415,
        Keysym::KP_Separator => 57416,
        Keysym::KP_Left => 57417,
        Keysym::KP_Right => 57418,
        Keysym::KP_Up => 57419,
        Keysym::KP_Down => 57420,
        Keysym::KP_Page_Up => 57421,
        Keysym::KP_Page_Down => 57422,
        Keysym::KP_Home => 57423,
        Keysym::KP_End => 57424,
        Keysym::KP_Insert => 57425,
        Keysym::KP_Delete => 57426,
        Keysym::XF86_AudioPlay => 57428,
        Keysym::XF86_AudioPause => 57429,
        Keysym::XF86_AudioStop => 57432,
        Keysym::XF86_AudioForward => 57433,
        Keysym::XF86_AudioRewind => 57434,
        Keysym::XF86_AudioNext => 57435,
        Keysym::XF86_AudioPrev => 57436,
        Keysym::XF86_AudioRecord => 57437,
        Keysym::XF86_AudioLowerVolume => 57438,
        Keysym::XF86_AudioRaiseVolume => 57439,
        Keysym::XF86_AudioMute => 57440,
        Keysym::Shift_L => 57441,
        Keysym::Control_L => 57442,
        Keysym::Alt_L => 57443,
        Keysym::Super_L => 57444,
        Keysym::Hyper_L => 57445,
        Keysym::Meta_L => 57446,
        Keysym::Shift_R => 57447,
        Keysym::Control_R => 57448,
        Keysym::Alt_R => 57449,
        Keysym::Super_R => 57450,
        Keysym::Hyper_R => 57451,
        Keysym::Meta_R => 57452,
        Keysym::ISO_Level3_Shift => 57453,
        Keysym::ISO_Level5_Shift => 57454,
        _ => return None,
    };
    Some(Code(number, 'u'))
}

pub(super) fn modifier(sym: Keysym) -> u8 {
    match sym {
        Keysym::Shift_L | Keysym::Shift_R => 1,
        Keysym::Alt_L | Keysym::Alt_R => 2,
        Keysym::Control_L | Keysym::Control_R => 4,
        Keysym::Super_L | Keysym::Super_R => 8,
        Keysym::Hyper_L | Keysym::Hyper_R => 16,
        Keysym::Meta_L | Keysym::Meta_R => 32,
        _ => 0,
    }
}

fn modifier_bits(modifiers: Modifiers) -> u8 {
    u8::from(modifiers.shift)
        | u8::from(modifiers.alt) << 1
        | u8::from(modifiers.ctrl) << 2
        | u8::from(modifiers.logo) << 3
        | u8::from(modifiers.caps_lock) << 6
        | u8::from(modifiers.num_lock) << 7
}

fn associated(out: &mut String, text: &str) {
    for (index, ch) in text.chars().filter(|c| !c.is_control()).enumerate() {
        let separator = if index == 0 { ';' } else { ':' };
        write!(out, "{separator}{}", u32::from(ch)).unwrap();
    }
}

pub(in crate::wayland) fn commit(text: String, flags: u8) -> Option<Vec<u8>> {
    if flags & ALL == 0 {
        return Some(text.into_bytes());
    }
    if flags & TEXT == 0 || text.chars().all(char::is_control) {
        return None;
    }
    let mut out = String::from("\x1b[0;");
    associated(&mut out, &text);
    out.push('u');
    Some(out.into_bytes())
}

pub(in crate::wayland) struct Encoded {
    pub(in crate::wayland) bytes: Vec<u8>,
    pub(in crate::wayland) release: bool,
}

impl Key {
    pub(super) fn repeated(self, sym: Keysym) -> Self {
        Self { sym, ..self }
    }

    pub(super) fn synthetic(sym: Keysym) -> Self {
        Self {
            sym,
            plain: None,
            shifted: None,
            base: None,
        }
    }

    pub(in crate::wayland) fn encode(
        self,
        utf8: Option<&str>,
        modifiers: Modifiers,
        modes: TerminalInputModes,
        kind: Kind,
        held_modifiers: u8,
    ) -> Option<Encoded> {
        let flags = modes.kitty_keyboard;
        let all = flags & ALL != 0;
        let disambiguate = all || flags & DISAMBIGUATE != 0;
        let events = flags & EVENTS != 0;
        let releasing = kind == Kind::Release;
        if releasing && !events {
            return None;
        }
        let legacy = || {
            if releasing {
                return None;
            }
            Some(Encoded {
                bytes: legacy_input(self.sym, utf8, modifiers, modes)?,
                release: false,
            })
        };
        if !disambiguate && !events {
            return legacy();
        }
        let own_bit = modifier(self.sym);
        let mut bits = (modifier_bits(modifiers) & !own_bit) | held_modifiers;
        if !releasing {
            bits |= own_bit;
        }
        if kind == Kind::Press {
            match self.sym {
                Keysym::ISO_Left_Tab => bits |= SHIFT,
                // The compositor sends the updated lock mask after key-down.
                Keysym::Caps_Lock => bits ^= 64,
                Keysym::Num_Lock => bits ^= 128,
                _ => {}
            }
        }
        let code = if let Some(code) = function(self.sym) {
            if !all && matches!(code, Code(57358..=57360 | 57441..=57454, 'u')) {
                return None;
            }
            if !all && bits & !LOCKS == 0 && matches!(code, Code(9 | 13 | 127, 'u')) {
                return legacy();
            }
            if !disambiguate && (self.sym == Keysym::Escape || self.sym.is_keypad_key()) {
                return legacy();
            }
            code
        } else {
            // A compose sequence in progress has no text yet. Ordinary keys
            // still go straight to the application unless it requested ALL.
            if !releasing && bits & SHORTCUT_MODS == 0 {
                utf8.filter(|text| !text.is_empty())?;
            }
            if !releasing && (!disambiguate || (!all && bits & SHORTCUT_MODS == 0)) {
                return legacy();
            }
            let plain = self
                .plain
                .or_else(|| self.sym.key_char()?.to_lowercase().next());
            Code(u32::from(plain.filter(|c| !c.is_control())?), 'u')
        };
        let text = utf8.filter(|text| {
            all && flags & TEXT != 0
                && !releasing
                && bits & SHORTCUT_MODS == 0
                && text.chars().any(|c| !c.is_control())
        });
        let event = if events { kind } else { Kind::Press };
        Some(Encoded {
            bytes: self.sequence(code, bits, event, flags, text),
            release: events && (all || !matches!(code, Code(9 | 13 | 127, 'u'))),
        })
    }

    fn sequence(
        self,
        Code(number, suffix): Code,
        bits: u8,
        event: Kind,
        flags: u8,
        text: Option<&str>,
    ) -> Vec<u8> {
        let mut out = String::from("\x1b[");
        if number != 1 || bits != 0 || event != Kind::Press || suffix == 'u' {
            write!(out, "{number}").unwrap();
        }
        if flags & ALTERNATES != 0 && suffix == 'u' && function(self.sym).is_none() {
            let shifted = self
                .shifted
                .filter(|&c| bits & SHIFT != 0 && u32::from(c) != number);
            if let Some(ch) = shifted {
                write!(out, ":{}", u32::from(ch)).unwrap();
            }
            if let Some(ch) = self.base.filter(|&c| u32::from(c) != number) {
                if shifted.is_none() {
                    out.push(':');
                }
                write!(out, ":{}", u32::from(ch)).unwrap();
            }
        }
        if bits != 0 || event != Kind::Press {
            write!(out, ";{}", u16::from(bits) + 1).unwrap();
            match event {
                Kind::Press => {}
                Kind::Repeat => out.push_str(":2"),
                Kind::Release => out.push_str(":3"),
            }
        } else if text.is_some() {
            out.push(';');
        }
        if let Some(text) = text {
            associated(&mut out, text);
        }
        out.push(suffix);
        out.into_bytes()
    }
}

#[cfg(test)]
pub(super) fn modes(flags: u8) -> TerminalInputModes {
    TerminalInputModes {
        application_cursor: true,
        application_keypad: true,
        kitty_keyboard: flags,
        focus_reporting: false,
        bracketed_paste: false,
        cursor_visible: true,
        cursor_blink: true,
        mouse_tracking: splinterm_protocol::MouseTracking::None,
        sgr_mouse: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(sym: Keysym, text: &str, modifiers: Modifiers, flags: u8) -> String {
        let event = Key::synthetic(sym).encode(Some(text), modifiers, modes(flags), Kind::Press, 0);
        String::from_utf8(event.map_or_else(Vec::new, |e| e.bytes)).unwrap()
    }

    #[test]
    fn disambiguation_preserves_plain_text_and_reset_keys() {
        let plain = Modifiers::default();
        let ctrl = Modifiers {
            ctrl: true,
            ..plain
        };
        let shift = Modifiers {
            shift: true,
            ..plain
        };
        assert_eq!(press(Keysym::a, "a", plain, 1), "a");
        assert_eq!(press(Keysym::A, "A", shift, 1), "A");
        assert_eq!(press(Keysym::Escape, "", plain, 1), "\x1b[27u");
        assert_eq!(
            press(
                Keysym::bracketleft,
                "[",
                Modifiers { alt: true, ..plain },
                1
            ),
            "\x1b[91;3u"
        );
        assert_eq!(press(Keysym::i, "\t", ctrl, 1), "\x1b[105;5u");
        assert_eq!(press(Keysym::space, "\0", ctrl, 1), "\x1b[32;5u");
        assert_eq!(
            press(
                Keysym::A,
                "\x01",
                Modifiers {
                    shift: true,
                    ..ctrl
                },
                1
            ),
            "\x1b[97;6u"
        );
        for (sym, text, code) in [
            (Keysym::Return, "\r", 13),
            (Keysym::Tab, "\t", 9),
            (Keysym::BackSpace, "\x7f", 127),
        ] {
            assert_eq!(press(sym, text, plain, 3), text);
            assert_eq!(press(sym, text, ctrl, 1), format!("\x1b[{code};5u"));
            assert_eq!(press(sym, text, plain, 8), format!("\x1b[{code}u"));
        }
        assert_eq!(press(Keysym::ISO_Left_Tab, "", shift, 1), "\x1b[9;2u");
        assert_eq!(press(Keysym::Shift_L, "", plain, 1), "");
        assert_eq!(press(Keysym::Shift_L, "", plain, 8), "\x1b[57441;2u");
        assert_eq!(press(Keysym::Control_R, "", plain, 8), "\x1b[57448;5u");
    }

    #[test]
    fn keypad_is_distinct_even_with_application_keypad_and_num_lock() {
        let plain = Modifiers::default();
        for n in 0..10 {
            let text = n.to_string();
            let sym = Keysym::new(Keysym::KP_0.raw() + n);
            assert_eq!(press(sym, &text, plain, 1), format!("\x1b[{}u", 57399 + n));
            assert_eq!(
                press(Keysym::new(Keysym::_0.raw() + n), &text, plain, 1),
                text
            );
        }
        for (i, sym) in [
            Keysym::KP_Decimal,
            Keysym::KP_Divide,
            Keysym::KP_Multiply,
            Keysym::KP_Subtract,
            Keysym::KP_Add,
            Keysym::KP_Enter,
            Keysym::KP_Equal,
            Keysym::KP_Separator,
            Keysym::KP_Left,
            Keysym::KP_Right,
            Keysym::KP_Up,
            Keysym::KP_Down,
            Keysym::KP_Page_Up,
            Keysym::KP_Page_Down,
            Keysym::KP_Home,
            Keysym::KP_End,
            Keysym::KP_Insert,
            Keysym::KP_Delete,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(press(sym, "", plain, 1), format!("\x1b[{}u", 57409 + i));
        }
        assert_eq!(press(Keysym::KP_Begin, "", plain, 1), "\x1b[E");
        let lock = Modifiers {
            num_lock: true,
            ..plain
        };
        assert_eq!(press(Keysym::KP_7, "7", lock, 1), "\x1b[57406;129u");
        assert_eq!(press(Keysym::_7, "7", lock, 1), "7");
        assert_eq!(press(Keysym::KP_7, "7", lock, 0), "\x1bOw");
        assert_eq!(press(Keysym::KP_Enter, "\r", lock, 0), "\r");
    }

    #[test]
    fn functional_keys_and_repeat_fields_use_canonical_csi_forms() {
        let plain = Modifiers::default();
        for (sym, expected) in [
            (Keysym::Up, "A"),
            (Keysym::Home, "H"),
            (Keysym::End, "F"),
            (Keysym::F1, "P"),
            (Keysym::F2, "Q"),
            (Keysym::F3, "13~"),
            (Keysym::F4, "S"),
            (Keysym::F5, "15~"),
            (Keysym::F12, "24~"),
            (Keysym::F13, "57376u"),
            (Keysym::F35, "57398u"),
            (Keysym::XF86_AudioMute, "57440u"),
        ] {
            assert_eq!(press(sym, "", plain, 1), format!("\x1b[{expected}"));
        }
        let up = Key::synthetic(Keysym::Up);
        let repeat = |flags| {
            up.encode(None, plain, modes(flags), Kind::Repeat, 0)
                .unwrap()
                .bytes
        };
        assert_eq!(repeat(1), b"\x1b[A");
        assert_eq!(repeat(3), b"\x1b[1;1:2A");
        assert_eq!(
            up.encode(None, plain, modes(2), Kind::Release, 0)
                .unwrap()
                .bytes,
            b"\x1b[1;1:3A"
        );
        assert!(up.encode(None, plain, modes(1), Kind::Release, 0).is_none());
        assert_eq!(
            press(
                Keysym::Up,
                "",
                Modifiers {
                    logo: true,
                    ..plain
                },
                1
            ),
            "\x1b[1;9A"
        );
        let locks = Modifiers {
            caps_lock: true,
            num_lock: true,
            ..plain
        };
        assert_eq!(press(Keysym::a, "A", locks, ALL | TEXT), "\x1b[97;193;65u");
    }

    #[test]
    fn layout_uses_unshifted_keys_and_reports_alternates_only_when_requested() {
        let mut layout = Layout::default();
        layout.replace(
            r#"xkb_keymap {
            xkb_keycodes { minimum = 8; maximum = 255; <AE12> = 21; <AC01> = 38; };
            xkb_types { type "TWO_LEVEL" { modifiers = Shift; map[Shift] = Level2; }; };
            xkb_compatibility {};
            xkb_symbols {
                key <AE12> { [ equal, plus ] };
                key <AC01> { [ a, A ], [ Cyrillic_ef, Cyrillic_EF ] };
            };
        };"#
            .into(),
        );
        assert!(layout.keymap.is_some());
        let mut event = KeyEvent {
            time: 0,
            raw_code: 13,
            keysym: Keysym::plus,
            utf8: Some("+".into()),
        };
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let encoded = |key: Key, modifiers, flags| {
            key.encode(Some("+"), modifiers, modes(flags), Kind::Press, 0)
                .unwrap()
                .bytes
        };
        assert_eq!(encoded(layout.key(&event), shift, 31), b"\x1b[61:43;2;43u");
        assert_eq!(encoded(layout.key(&event), shift, 9), b"\x1b[61;2u");
        assert_eq!(encoded(layout.key(&event), shift, 5), b"+");
        layout.group = 1;
        event.raw_code = 30;
        event.keysym = Keysym::Cyrillic_ef;
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert_eq!(encoded(layout.key(&event), ctrl, 5), b"\x1b[1092::97;5u");
        assert_eq!(
            encoded(
                layout.key(&event),
                Modifiers {
                    ctrl: true,
                    ..shift
                },
                5
            ),
            b"\x1b[1092:1060:97;6u"
        );
    }

    #[test]
    fn lock_key_reports_the_new_state_on_press() {
        let plain = Modifiers::default();
        let locked = Modifiers {
            num_lock: true,
            ..plain
        };
        assert_eq!(press(Keysym::Num_Lock, "", plain, ALL), "\x1b[57360;129u");
        assert_eq!(press(Keysym::Num_Lock, "", locked, ALL), "\x1b[57360u");
        assert_eq!(press(Keysym::Caps_Lock, "", plain, ALL), "\x1b[57358;65u");
    }

    #[test]
    fn associated_text_handles_compose_and_ime_without_control_injection() {
        let plain = Modifiers::default();
        assert_eq!(press(Keysym::e, "é", plain, 31), "\x1b[101;;233u");
        assert_eq!(press(Keysym::e, "é", plain, 17), "é");
        assert_eq!(press(Keysym::e, "", plain, 31), "");
        assert_eq!(
            press(
                Keysym::c,
                "\x03",
                Modifiers {
                    ctrl: true,
                    ..plain
                },
                31
            ),
            "\x1b[99;5u"
        );
        assert_eq!(
            commit("\x1b界\u{85}é".into(), 24).unwrap(),
            b"\x1b[0;;30028:233u"
        );
        assert_eq!(commit("é".into(), 1).unwrap(), "é".as_bytes());
        assert_eq!(commit("\x1b".into(), 31), None);
        assert_eq!(commit("é".into(), 8), None);
    }
}
