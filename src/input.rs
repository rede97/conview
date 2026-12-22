use cpui::{Input, Key, KeyCode, Response, Shortcut, Ui};
use winc_pty::input::{DISAMBIGUATE, Key as TermKey, Mods, encode};
use winc_pty::protocol::Modes;

// .ime() already claims the editing keys, including arrows, Enter and Space.
pub const KEYS: &[Key] = &[
    Key::Tab,
    Key::Escape,
    Key::Insert,
    Key::PageUp,
    Key::PageDown,
    Key::F1,
    Key::F2,
    Key::F3,
    Key::F4,
    Key::F5,
    Key::F6,
    Key::F7,
    Key::F8,
    Key::F9,
    Key::F10,
    Key::F11,
    Key::F12,
];

pub fn collect(
    ui: &mut Ui<'_>,
    response: &Response,
    mode: Modes,
    keyboard: u8,
    out: &mut Vec<u8>,
) -> bool {
    let Some(ime) = ui.ime_on(response) else {
        return false;
    };
    let text = ime.text();
    if !text.is_empty() {
        // CPUI inserts Space and clipboard contents here too. A paste held until
        // after an editing key can arrive without the original paste shortcut.
        if ime.pasted() || text.contains(char::is_control) {
            paste(text, mode.has(Modes::BRACKETED_PASTE), out);
        } else {
            encode(TermKey::Text(text), Mods::default(), mode, keyboard, out);
        }
    }
    let detach = keys(ui.input(), mode, keyboard, out);
    if ui.input().keys.contains(&Key::Tab) {
        ui.take_key(Key::Tab);
    }
    detach
}

// Winc's paste uses CR even inside brackets and leaves other controls intact.
pub(super) fn paste(text: &str, bracketed: bool, out: &mut Vec<u8>) {
    if bracketed {
        out.extend_from_slice(b"\x1b[200~");
    }
    // Strip control codes (including ESC, ETX and C1 CSI) so clipboard data
    // cannot end the bracket early. Keep tabs and normalize CRLF as one line.
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if c == '\t' || !c.is_control() {
            continue;
        }
        out.extend_from_slice(&text.as_bytes()[start..i]);
        if c == '\r' || (c == '\n' && !text[..i].ends_with('\r')) {
            out.push(if bracketed { b'\n' } else { b'\r' });
        }
        start = i + c.len_utf8();
    }
    out.extend_from_slice(&text.as_bytes()[start..]);
    if bracketed {
        out.extend_from_slice(b"\x1b[201~");
    }
}

fn keys(input: &Input, mode: Modes, keyboard: u8, out: &mut Vec<u8>) -> bool {
    // Shortcuts retain modifiers even for keys claimed by .ime(). CPUI also
    // emits an editing key for each named key and Ctrl+A/C/X/Y/Z. Pair them
    // once: CPUI can defer a suffix of the editing keys to a later UI pass.
    let mut editing = input.keys.iter();
    for &Shortcut { key, mods } in &input.shortcuts {
        let mods = Mods {
            ctrl: mods.ctrl,
            shift: mods.shift,
            alt: mods.alt,
        };
        match key {
            KeyCode::Char(c) if mods.ctrl => {
                if matches!(c, 'a' | 'c' | 'x' | 'y' | 'z') && editing.next().is_none() {
                    continue;
                }
                if mods.alt || c == 'v' {
                    continue;
                }
                if c == ']' && !mods.shift {
                    return true;
                }
                // CPUI gives the unshifted key. Legacy Ctrl+? sends DEL, but
                // Kitty reports the slash key and Shift separately.
                let c = if c == '/' && mods.shift && keyboard & DISAMBIGUATE == 0 {
                    '?'
                } else {
                    c
                };
                encode(TermKey::Char(c), mods, mode, keyboard, out);
            }
            KeyCode::Named(Key::Space) if mods.ctrl => {
                encode(TermKey::Char(' '), mods, mode, keyboard, out);
            }
            KeyCode::Named(Key::Insert) if mods.shift && !mods.ctrl => {} // Paste.
            KeyCode::Named(key) if editing.next().is_some() => {
                named(key, mods, mode, keyboard, out)
            }
            _ => {}
        }
    }
    let held = Mods {
        ctrl: input.command,
        shift: input.shift,
        ..Mods::default()
    };
    for &key in editing {
        named(key, held, mode, keyboard, out);
    }
    false
}

fn named(key: Key, mut mods: Mods, mode: Modes, keyboard: u8, out: &mut Vec<u8>) {
    // Deferred editing actions can arrive after Ctrl has been released.
    mods.ctrl |= matches!(
        key,
        Key::WordLeft
            | Key::WordRight
            | Key::SelectAll
            | Key::Copy
            | Key::Cut
            | Key::Redo
            | Key::Undo
    );
    let key = match key {
        Key::Escape => TermKey::Escape,
        Key::Enter => TermKey::Enter,
        Key::Tab => TermKey::Tab,
        Key::Backspace => TermKey::Backspace,
        Key::SelectAll => TermKey::Char('a'),
        Key::Copy => TermKey::Char('c'),
        Key::Cut => TermKey::Char('x'),
        Key::Redo if !mods.shift => TermKey::Char('y'),
        Key::Undo | Key::Redo => TermKey::Char('z'),
        Key::Up => TermKey::Up,
        Key::Down => TermKey::Down,
        Key::Right | Key::WordRight => TermKey::Right,
        Key::Left | Key::WordLeft => TermKey::Left,
        Key::Home => TermKey::Home,
        Key::End => TermKey::End,
        Key::Insert => TermKey::Insert,
        Key::Delete => TermKey::Delete,
        Key::PageUp => TermKey::PageUp,
        Key::PageDown => TermKey::PageDown,
        Key::F1 => TermKey::F(1),
        Key::F2 => TermKey::F(2),
        Key::F3 => TermKey::F(3),
        Key::F4 => TermKey::F(4),
        Key::F5 => TermKey::F(5),
        Key::F6 => TermKey::F(6),
        Key::F7 => TermKey::F(7),
        Key::F8 => TermKey::F(8),
        Key::F9 => TermKey::F(9),
        Key::F10 => TermKey::F(10),
        Key::F11 => TermKey::F(11),
        Key::F12 => TermKey::F(12),
        _ => return,
    };
    encode(key, mods, mode, keyboard, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_cannot_end_a_bracket_or_inject_controls() {
        let mut out = Vec::new();
        paste("中\t\r\n\x1b[201~\x03\u{9b}201~", true, &mut out);
        paste("a\nb\r\nc\r", false, &mut out);
        assert_eq!(out, "\x1b[200~中\t\n[201~201~\x1b[201~a\rb\rc\r".as_bytes());
    }

    #[test]
    fn shortcuts_do_not_duplicate_editing_keys_or_pasted_text() {
        let mut input = Input::default();
        for c in ['c', 'd', 'v', 'z', ']'] {
            input.push_shortcut(Shortcut::new(c).ctrl());
        }
        let mut out = Vec::new();
        assert!(keys(&input, Modes::default(), 0, &mut out));
        assert_eq!(out, b"\x03\x04\x1a");
    }

    #[test]
    fn kitty_disambiguates_shortcuts_but_keeps_paste_and_detach_local() {
        let mut input = Input::default();
        input.push_shortcut(Shortcut::new('c').ctrl());
        input.push_shortcut(Shortcut::new('v').ctrl());
        input.push_shortcut(Shortcut::new(Key::Insert).shift());
        input.push_shortcut(Shortcut::new(Key::Space).ctrl());
        input.push_shortcut(Shortcut::new('/').ctrl().shift());
        input.push_shortcut(Shortcut::new(Key::Escape));
        input.push_shortcut(Shortcut::new(']').ctrl());
        let mut out = Vec::new();
        assert!(keys(&input, Modes::default(), DISAMBIGUATE, &mut out));
        assert_eq!(out, b"\x1b[99;5u\x1b[32;5u\x1b[47;6u\x1b[27u");
    }

    #[test]
    fn deferred_editing_actions_keep_ctrl_after_release() {
        let mut input = Input::default();
        input.push_key(Key::Copy);
        input.push_key(Key::WordLeft);
        let mut out = Vec::new();
        keys(&input, Modes::default(), DISAMBIGUATE, &mut out);
        assert_eq!(out, b"\x1b[99;5u\x1b[1;5D");
    }

    #[test]
    fn legacy_ctrl_question_mark_sends_del_and_enter_respects_newline_mode() {
        let mut input = Input::default();
        input.push_shortcut(Shortcut::new('/').ctrl().shift());
        input.push_shortcut(Shortcut::new(Key::Enter));
        let mut out = Vec::new();
        keys(&input, Modes(Modes::NEWLINE), 0, &mut out);
        assert_eq!(out, b"\x7f\r\n");
    }

    #[test]
    fn modified_keys_use_csi_even_in_application_mode() {
        let mut input = Input::default();
        input.push_shortcut(Shortcut::new(Key::Left));
        input.push_shortcut(Shortcut::new(Key::Left).ctrl());
        input.push_shortcut(Shortcut::new(Key::F12).shift());
        let mut out = Vec::new();
        keys(&input, Modes(Modes::APP_CURSOR), 0, &mut out);
        assert_eq!(out, b"\x1bOD\x1b[1;5D\x1b[24;2~");
    }
}
