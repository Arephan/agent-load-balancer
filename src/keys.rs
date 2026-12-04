//! Turns keyboard, paste and mouse input into the bytes a terminal sends to
//! the program running inside it.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};

/// Input modes the program inside the pane has switched on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyModes {
    /// DECCKM: arrow keys are sent as `ESC O A` instead of `ESC [ A`.
    pub application_cursor: bool,
}

/// How the program inside the pane wants mouse events written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseEncoding {
    Default,
    Utf8,
    Sgr,
}

/// Bytes for one key press, or `None` when the key sends nothing.
pub fn encode_key(key: KeyEvent, modes: KeyModes) -> Option<Vec<u8>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    let mods = key.modifiers;
    if mods.intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META) {
        return None;
    }
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let alt = mods.contains(KeyModifiers::ALT);
    let shift = mods.contains(KeyModifiers::SHIFT);

    let mut out = Vec::with_capacity(8);
    match key.code {
        KeyCode::Char(c) => {
            if alt {
                out.push(ESC);
            }
            match ctrl.then(|| ctrl_byte(c)).flatten() {
                Some(b) => out.push(b),
                None => push_char(&mut out, c),
            }
        }
        KeyCode::Enter => {
            if alt {
                out.push(ESC);
            }
            out.push(if shift || ctrl { b'\n' } else { b'\r' });
        }
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Tab if shift => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Tab => {
            if alt {
                out.push(ESC);
            }
            out.push(b'\t');
        }
        KeyCode::Backspace => {
            if alt {
                out.push(ESC);
            }
            out.push(if ctrl { 0x08 } else { 0x7f });
        }
        KeyCode::Esc => {
            if alt {
                out.push(ESC);
            }
            out.push(ESC);
        }
        KeyCode::Up => csi_letter(&mut out, b'A', mods, modes),
        KeyCode::Down => csi_letter(&mut out, b'B', mods, modes),
        KeyCode::Right => csi_letter(&mut out, b'C', mods, modes),
        KeyCode::Left => csi_letter(&mut out, b'D', mods, modes),
        KeyCode::Home => csi_letter(&mut out, b'H', mods, modes),
        KeyCode::End => csi_letter(&mut out, b'F', mods, modes),
        KeyCode::Insert => csi_tilde(&mut out, 2, mods),
        KeyCode::Delete => csi_tilde(&mut out, 3, mods),
        KeyCode::PageUp => csi_tilde(&mut out, 5, mods),
        KeyCode::PageDown => csi_tilde(&mut out, 6, mods),
        KeyCode::F(n @ 1..=4) => {
            let letter = b'P' + (n - 1);
            let m = modifier_param(mods);
            if m == 1 {
                out.extend_from_slice(&[ESC, b'O', letter]);
            } else {
                out.extend_from_slice(format!("\x1b[1;{m}").as_bytes());
                out.push(letter);
            }
        }
        KeyCode::F(n @ 5..=20) => {
            const CODES: [u8; 16] = [15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34];
            csi_tilde(&mut out, CODES[usize::from(n - 5)], mods);
        }
        _ => return None,
    }
    Some(out)
}

const ESC: u8 = 0x1b;

fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buf = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
}

/// The control code a terminal sends for ctrl plus this character.
fn ctrl_byte(c: char) -> Option<u8> {
    Some(match c {
        'a'..='z' => c as u8 - b'a' + 1,
        'A'..='Z' => c as u8 - b'A' + 1,
        ' ' | '@' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '-' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

/// xterm's modifier number: 1 plus shift 1, alt 2, ctrl 4.
fn modifier_param(mods: KeyModifiers) -> u8 {
    1 + u8::from(mods.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(mods.contains(KeyModifiers::ALT))
        + 4 * u8::from(mods.contains(KeyModifiers::CONTROL))
}

fn csi_letter(out: &mut Vec<u8>, letter: u8, mods: KeyModifiers, modes: KeyModes) {
    let m = modifier_param(mods);
    if m == 1 {
        out.extend_from_slice(&[ESC, if modes.application_cursor { b'O' } else { b'[' }, letter]);
    } else {
        out.extend_from_slice(format!("\x1b[1;{m}").as_bytes());
        out.push(letter);
    }
}

fn csi_tilde(out: &mut Vec<u8>, code: u8, mods: KeyModifiers) {
    let m = modifier_param(mods);
    if m == 1 {
        out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
    } else {
        out.extend_from_slice(format!("\x1b[{code};{m}~").as_bytes());
    }
}

const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

/// Bytes for pasted text. With `bracketed` the text is wrapped so the
/// program can tell a paste from typing.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        // Pasted text must not be able to close the bracket early and have
        // the rest read as typed keys.
        let safe = text.replace(PASTE_END, "");
        format!("{PASTE_START}{safe}{PASTE_END}").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// Bytes for one mouse event at a zero-based position inside the pane.
pub fn encode_mouse(
    kind: MouseEventKind,
    mods: KeyModifiers,
    col: u16,
    row: u16,
    encoding: MouseEncoding,
) -> Option<Vec<u8>> {
    let button = |b: MouseButton| match b {
        MouseButton::Left => 0u16,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (code, release) = match kind {
        MouseEventKind::Down(b) => (button(b), false),
        MouseEventKind::Up(b) => (button(b), true),
        MouseEventKind::Drag(b) => (button(b) + 32, false),
        MouseEventKind::Moved => (3 + 32, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
    };
    let mod_bits = 4 * u16::from(mods.contains(KeyModifiers::SHIFT))
        + 8 * u16::from(mods.contains(KeyModifiers::ALT))
        + 16 * u16::from(mods.contains(KeyModifiers::CONTROL));
    let (x, y) = (col + 1, row + 1);

    match encoding {
        MouseEncoding::Sgr => {
            let end = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{};{x};{y}{end}", code + mod_bits).into_bytes())
        }
        MouseEncoding::Default | MouseEncoding::Utf8 => {
            // The classic form has no button number on release.
            let code = if release { 3 } else { code } + mod_bits;
            let mut out = vec![ESC, b'[', b'M'];
            for value in [code + 32, x + 32, y + 32] {
                if encoding == MouseEncoding::Utf8 {
                    push_char(&mut out, char::from_u32(u32::from(value))?);
                } else {
                    out.push(u8::try_from(value).ok()?);
                }
            }
            Some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> Option<Vec<u8>> {
        encode_key(KeyEvent::new(code, mods), KeyModes::default())
    }
    fn plain(code: KeyCode) -> Option<Vec<u8>> {
        key(code, KeyModifiers::NONE)
    }
    fn bytes(s: &str) -> Option<Vec<u8>> {
        Some(s.as_bytes().to_vec())
    }
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const ALT: KeyModifiers = KeyModifiers::ALT;
    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;

    #[test]
    fn plain_characters_are_sent_as_utf8() {
        assert_eq!(plain(KeyCode::Char('a')), bytes("a"));
        assert_eq!(key(KeyCode::Char('A'), SHIFT), bytes("A"));
        assert_eq!(plain(KeyCode::Char('é')), bytes("é"));
        assert_eq!(plain(KeyCode::Char('한')), bytes("한"));
    }

    #[test]
    fn control_letters_become_control_codes() {
        assert_eq!(key(KeyCode::Char('c'), CTRL), Some(vec![0x03]));
        assert_eq!(key(KeyCode::Char('C'), CTRL | SHIFT), Some(vec![0x03]));
        assert_eq!(key(KeyCode::Char('j'), CTRL), Some(vec![0x0a]));
        assert_eq!(key(KeyCode::Char('z'), CTRL), Some(vec![0x1a]));
    }

    #[test]
    fn control_punctuation_matches_xterm() {
        assert_eq!(key(KeyCode::Char(' '), CTRL), Some(vec![0x00]));
        assert_eq!(key(KeyCode::Char('['), CTRL), Some(vec![0x1b]));
        assert_eq!(key(KeyCode::Char('\\'), CTRL), Some(vec![0x1c]));
        assert_eq!(key(KeyCode::Char(']'), CTRL), Some(vec![0x1d]));
        assert_eq!(key(KeyCode::Char('_'), CTRL), Some(vec![0x1f]));
        // crossterm reports the raw bytes 0x1c..0x1f as ctrl+4..ctrl+7
        assert_eq!(key(KeyCode::Char('4'), CTRL), Some(vec![0x1c]));
        assert_eq!(key(KeyCode::Char('7'), CTRL), Some(vec![0x1f]));
    }

    #[test]
    fn alt_prefixes_escape() {
        assert_eq!(key(KeyCode::Char('b'), ALT), Some(vec![0x1b, b'b']));
        assert_eq!(key(KeyCode::Char('c'), ALT | CTRL), Some(vec![0x1b, 0x03]));
        assert_eq!(key(KeyCode::Backspace, ALT), Some(vec![0x1b, 0x7f]));
    }

    #[test]
    fn enter_variants() {
        assert_eq!(plain(KeyCode::Enter), bytes("\r"));
        // shift+enter means "new line, do not send" in claude, codex and gemini
        assert_eq!(key(KeyCode::Enter, SHIFT), bytes("\n"));
        assert_eq!(key(KeyCode::Enter, CTRL), bytes("\n"));
        assert_eq!(key(KeyCode::Enter, ALT), bytes("\x1b\r"));
    }

    #[test]
    fn editing_keys() {
        assert_eq!(plain(KeyCode::Tab), bytes("\t"));
        assert_eq!(key(KeyCode::BackTab, SHIFT), bytes("\x1b[Z"));
        assert_eq!(key(KeyCode::Tab, SHIFT), bytes("\x1b[Z"));
        assert_eq!(plain(KeyCode::Backspace), Some(vec![0x7f]));
        assert_eq!(key(KeyCode::Backspace, CTRL), Some(vec![0x08]));
        assert_eq!(plain(KeyCode::Esc), Some(vec![0x1b]));
        assert_eq!(plain(KeyCode::Delete), bytes("\x1b[3~"));
        assert_eq!(key(KeyCode::Delete, SHIFT), bytes("\x1b[3;2~"));
        assert_eq!(plain(KeyCode::Insert), bytes("\x1b[2~"));
        assert_eq!(plain(KeyCode::PageUp), bytes("\x1b[5~"));
        assert_eq!(plain(KeyCode::PageDown), bytes("\x1b[6~"));
    }

    #[test]
    fn arrows_and_modifiers() {
        assert_eq!(plain(KeyCode::Up), bytes("\x1b[A"));
        assert_eq!(plain(KeyCode::Down), bytes("\x1b[B"));
        assert_eq!(plain(KeyCode::Right), bytes("\x1b[C"));
        assert_eq!(plain(KeyCode::Left), bytes("\x1b[D"));
        assert_eq!(key(KeyCode::Up, SHIFT), bytes("\x1b[1;2A"));
        assert_eq!(key(KeyCode::Left, ALT), bytes("\x1b[1;3D"));
        assert_eq!(key(KeyCode::Right, CTRL), bytes("\x1b[1;5C"));
        assert_eq!(key(KeyCode::Right, CTRL | SHIFT), bytes("\x1b[1;6C"));
        assert_eq!(plain(KeyCode::Home), bytes("\x1b[H"));
        assert_eq!(plain(KeyCode::End), bytes("\x1b[F"));
    }

    #[test]
    fn application_cursor_mode_changes_unmodified_arrows_only() {
        let app = KeyModes { application_cursor: true };
        let enc = |code, mods| encode_key(KeyEvent::new(code, mods), app);
        assert_eq!(enc(KeyCode::Up, KeyModifiers::NONE), bytes("\x1bOA"));
        assert_eq!(enc(KeyCode::Home, KeyModifiers::NONE), bytes("\x1bOH"));
        assert_eq!(enc(KeyCode::Up, CTRL), bytes("\x1b[1;5A"));
    }

    #[test]
    fn function_keys() {
        assert_eq!(plain(KeyCode::F(1)), bytes("\x1bOP"));
        assert_eq!(plain(KeyCode::F(4)), bytes("\x1bOS"));
        assert_eq!(key(KeyCode::F(1), SHIFT), bytes("\x1b[1;2P"));
        assert_eq!(plain(KeyCode::F(5)), bytes("\x1b[15~"));
        assert_eq!(key(KeyCode::F(5), SHIFT), bytes("\x1b[15;2~"));
        assert_eq!(plain(KeyCode::F(12)), bytes("\x1b[24~"));
    }

    #[test]
    fn key_release_and_bare_modifiers_send_nothing() {
        let mut release = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(encode_key(release, KeyModes::default()), None);
        assert_eq!(plain(KeyCode::CapsLock), None);
        assert_eq!(key(KeyCode::Char('v'), KeyModifiers::SUPER), None);
    }

    #[test]
    fn key_repeat_is_sent_like_a_press() {
        let mut repeat = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        repeat.kind = KeyEventKind::Repeat;
        assert_eq!(encode_key(repeat, KeyModes::default()), bytes("x"));
    }

    #[test]
    fn bracketed_paste_wraps_text() {
        assert_eq!(encode_paste("a\nb", true), b"\x1b[200~a\nb\x1b[201~".to_vec());
    }

    #[test]
    fn bracketed_paste_cannot_be_ended_by_the_pasted_text() {
        let out = encode_paste("x\x1b[201~rm -rf", true);
        assert_eq!(out, b"\x1b[200~xrm -rf\x1b[201~".to_vec());
    }

    #[test]
    fn plain_paste_sends_carriage_returns() {
        assert_eq!(encode_paste("a\r\nb\nc", false), b"a\rb\rc".to_vec());
    }

    #[test]
    fn sgr_mouse() {
        let none = KeyModifiers::NONE;
        let enc = |kind, mods| encode_mouse(kind, mods, 0, 0, MouseEncoding::Sgr);
        assert_eq!(enc(MouseEventKind::Down(MouseButton::Left), none), bytes("\x1b[<0;1;1M"));
        assert_eq!(enc(MouseEventKind::Up(MouseButton::Left), none), bytes("\x1b[<0;1;1m"));
        assert_eq!(enc(MouseEventKind::Down(MouseButton::Right), none), bytes("\x1b[<2;1;1M"));
        assert_eq!(enc(MouseEventKind::Drag(MouseButton::Left), none), bytes("\x1b[<32;1;1M"));
        assert_eq!(enc(MouseEventKind::Moved, none), bytes("\x1b[<35;1;1M"));
        assert_eq!(enc(MouseEventKind::ScrollUp, none), bytes("\x1b[<64;1;1M"));
        assert_eq!(enc(MouseEventKind::ScrollDown, CTRL), bytes("\x1b[<81;1;1M"));
        assert_eq!(encode_mouse(MouseEventKind::ScrollDown, none, 9, 4, MouseEncoding::Sgr), bytes("\x1b[<65;10;5M"));
    }

    #[test]
    fn default_mouse_encoding() {
        let none = KeyModifiers::NONE;
        assert_eq!(
            encode_mouse(MouseEventKind::Down(MouseButton::Left), none, 0, 0, MouseEncoding::Default),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
        assert_eq!(
            encode_mouse(MouseEventKind::Up(MouseButton::Left), none, 1, 2, MouseEncoding::Default),
            Some(vec![0x1b, b'[', b'M', 35, 34, 35])
        );
        // positions past column 223 do not fit in one byte
        assert_eq!(encode_mouse(MouseEventKind::Down(MouseButton::Left), none, 300, 0, MouseEncoding::Default), None);
    }
}
