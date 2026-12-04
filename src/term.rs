//! The terminal an agent CLI believes it is running in: screen state plus
//! the answers a real terminal gives when a program asks it questions.

use std::num::NonZeroU16;
use std::time::{Duration, Instant};

/// Colours of the terminal alb itself runs in, passed on to agents that ask
/// so they pick the right light or dark theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostColors {
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
}

/// Things the program inside the pane asked for that the screen model does
/// not hold.
#[derive(Debug, Default)]
pub struct Hooks {
    replies: Vec<u8>,
    host_out: Vec<u8>,
    title: Option<String>,
    sync: bool,
    focus_events: bool,
    bell: bool,
    colors: HostColors,
}

impl Hooks {
    fn reply(&mut self, s: &str) {
        self.replies.extend_from_slice(s.as_bytes());
    }

    /// Sends an OSC sequence on to the host terminal unchanged.
    fn pass_osc(&mut self, params: &[&[u8]]) {
        self.host_out.extend_from_slice(b"\x1b]");
        self.host_out.extend_from_slice(&params.join(&b';'));
        self.host_out.extend_from_slice(b"\x1b\\");
    }
}

impl vt100::Callbacks for Hooks {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
        self.host_out.push(0x07);
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8], data: &[u8]) {
        self.pass_osc(&[b"52", ty, data]);
    }

    // paste_from_clipboard is left at its default, which does nothing: a
    // program inside a pane does not get to read the clipboard.

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, i2, c) {
            // DSR: "are you ok" and "where is the cursor"
            (None, None, 'n') if first == 5 => self.reply("\x1b[0n"),
            (None, None, 'n') if first == 6 => {
                let (row, col) = screen.cursor_position();
                self.reply(&format!("\x1b[{};{}R", row + 1, col + 1));
            }
            (Some(b'?'), None, 'n') if first == 6 => {
                let (row, col) = screen.cursor_position();
                self.reply(&format!("\x1b[?{};{}R", row + 1, col + 1));
            }
            // DA1 and DA2: "what kind of terminal are you". Programs send
            // DA1 after other questions and wait for it, so it must be
            // answered. The answer is the plain one tmux and screen give.
            (None, None, 'c') if first == 0 => self.reply("\x1b[?1;2c"),
            (Some(b'>'), None, 'c') if first == 0 => self.reply("\x1b[>1;10;0c"),
            // XTVERSION: "what is your name". The honest answer is alb.
            (Some(b'>'), None, 'q') if first == 0 => {
                self.reply(concat!("\x1bP>|alb ", env!("CARGO_PKG_VERSION"), "\x1b\\"));
            }
            (None, None, 't') if first == 18 => {
                let (rows, cols) = screen.size();
                self.reply(&format!("\x1b[8;{rows};{cols}t"));
            }
            // Modes vt100 does not model itself.
            (Some(b'?'), None, 'h' | 'l') => {
                let on = c == 'h';
                for mode in params.iter().filter_map(|p| p.first()) {
                    match mode {
                        1004 => self.focus_events = on,
                        2026 => self.sync = on,
                        _ => {}
                    }
                }
            }
            // DECRQM: "is this mode on". 1 = on, 2 = off, 0 = never heard of it.
            (Some(b'?'), Some(b'$'), 'p') => {
                let state = |on: bool| if on { 1 } else { 2 };
                let value = match first {
                    25 => state(!screen.hide_cursor()),
                    1004 => state(self.focus_events),
                    1049 => state(screen.alternate_screen()),
                    2004 => state(screen.bracketed_paste()),
                    2026 => state(self.sync),
                    _ => 0,
                };
                self.reply(&format!("\x1b[?{first};{value}$y"));
            }
            // Everything else stays unanswered. That includes the kitty
            // keyboard question (CSI ? u): alb sends classic key bytes, and
            // silence is how a terminal says it does not speak that protocol.
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        match params {
            [code @ (b"10" | b"11"), b"?"] => {
                let color = if *code == b"10" { self.colors.fg } else { self.colors.bg };
                if let Some((r, g, b)) = color {
                    let code = String::from_utf8_lossy(code);
                    self.reply(&format!("\x1b]{code};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\"));
                }
            }
            // Desktop notifications and progress (iTerm2, rxvt, kitty forms).
            [b"9" | b"99" | b"777", ..] => self.pass_osc(params),
            _ => {}
        }
    }
}

pub struct Emulator {
    parser: vt100::Parser<Hooks>,
    sync_started: Option<Instant>,
}

impl Emulator {
    pub fn new(rows: u16, cols: u16, scrollback: usize, colors: HostColors) -> Self {
        let hooks = Hooks { colors, ..Hooks::default() };
        Self { parser: vt100::Parser::new_with_callbacks(nz(rows), nz(cols), scrollback, hooks), sync_started: None }
    }

    /// Feeds bytes the program wrote to its terminal.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
        self.sync_started = match (self.parser.callbacks().sync, self.sync_started) {
            (false, _) => None,
            (true, None) => Some(Instant::now()),
            (true, started) => started,
        };
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.parser.set_size(nz(rows), nz(cols));
    }

    /// Bytes to write back to the program: answers to its questions.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.parser.callbacks_mut().replies)
    }

    /// Bytes to pass on to the terminal alb runs in: clipboard copies,
    /// desktop notifications, the bell.
    pub fn take_host_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.parser.callbacks_mut().host_out)
    }

    /// Whether the bell rang since the last call.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.parser.callbacks_mut().bell)
    }

    pub fn title(&self) -> Option<&str> {
        self.parser.callbacks().title.as_deref()
    }

    /// The program asked to be told when its terminal gains or loses focus.
    pub fn wants_focus_events(&self) -> bool {
        self.parser.callbacks().focus_events
    }

    /// True while the program is in the middle of redrawing and asked us not
    /// to show the half-finished frame. Gives up after `patience` so a
    /// program that never finishes cannot freeze the pane.
    pub fn in_sync_update(&self, patience: Duration) -> bool {
        self.sync_started.is_some_and(|started| started.elapsed() < patience)
    }

    /// Moves the view into history. Positive is older.
    pub fn scroll_by(&mut self, lines: isize) {
        let target = self.scrollback_offset().saturating_add_signed(lines);
        self.parser.screen_mut().set_scrollback(target);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.parser.screen_mut().set_scrollback(0);
    }

    /// Lines the view is scrolled back by. Zero means the live screen.
    pub fn scrollback_offset(&self) -> usize {
        self.parser.screen().scrollback()
    }
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n.max(1)).expect("max(1) is never zero")
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    fn emu() -> Emulator {
        Emulator::new(10, 40, 100, HostColors::default())
    }
    fn fed(bytes: &[u8]) -> Emulator {
        let mut e = emu();
        e.feed(bytes);
        e
    }
    fn replies(bytes: &[u8]) -> String {
        String::from_utf8(fed(bytes).take_replies()).unwrap()
    }

    #[test]
    fn printed_text_lands_on_the_screen() {
        assert_eq!(fed(b"hello").screen().contents(), "hello");
    }

    #[test]
    fn cursor_position_query_is_answered_with_the_position_at_that_moment() {
        // codex stops at startup if this question gets no answer
        assert_eq!(replies(b"\x1b[3;5H\x1b[6n\x1b[9;9H"), "\x1b[3;5R");
    }

    #[test]
    fn replies_are_handed_out_once() {
        let mut e = fed(b"\x1b[6n");
        assert_eq!(e.take_replies(), b"\x1b[1;1R");
        assert!(e.take_replies().is_empty());
    }

    #[test]
    fn device_status_query_reports_ok() {
        assert_eq!(replies(b"\x1b[5n"), "\x1b[0n");
    }

    #[test]
    fn device_attribute_queries_are_answered() {
        // programs send this last and wait for it, so silence means a hang
        assert_eq!(replies(b"\x1b[c"), "\x1b[?1;2c");
        assert_eq!(replies(b"\x1b[0c"), "\x1b[?1;2c");
        assert_eq!(replies(b"\x1b[>c"), "\x1b[>1;10;0c");
    }

    #[test]
    fn terminal_name_query_says_alb() {
        let r = replies(b"\x1b[>q");
        assert!(r.starts_with("\x1bP>|alb ") && r.ends_with("\x1b\\"), "{r:?}");
    }

    #[test]
    fn kitty_keyboard_query_gets_no_answer_because_alb_sends_classic_keys() {
        assert_eq!(replies(b"\x1b[?u"), "");
    }

    #[test]
    fn window_size_query_reports_rows_and_columns() {
        assert_eq!(replies(b"\x1b[18t"), "\x1b[8;10;40t");
    }

    #[test]
    fn colour_queries_are_answered_when_the_host_colours_are_known() {
        let colors = HostColors { fg: Some((0xff, 0xff, 0xff)), bg: Some((0x1e, 0x1e, 0x2e)) };
        let mut e = Emulator::new(10, 40, 0, colors);
        e.feed(b"\x1b]11;?\x07\x1b]10;?\x1b\\");
        assert_eq!(
            String::from_utf8(e.take_replies()).unwrap(),
            "\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\\x1b]10;rgb:ffff/ffff/ffff\x1b\\"
        );
    }

    #[test]
    fn colour_queries_stay_unanswered_when_the_host_colours_are_unknown() {
        assert_eq!(replies(b"\x1b]11;?\x07"), "");
    }

    #[test]
    fn synchronized_update_holds_the_frame_until_it_ends() {
        let mut e = fed(b"\x1b[?2026hhalf");
        assert!(e.in_sync_update(LONG));
        e.feed(b" done\x1b[?2026l");
        assert!(!e.in_sync_update(LONG));
    }

    #[test]
    fn synchronized_update_is_not_held_past_the_patience_limit() {
        let e = fed(b"\x1b[?2026h");
        assert!(!e.in_sync_update(Duration::ZERO));
    }

    #[test]
    fn mode_query_reports_synchronized_update_support() {
        assert_eq!(replies(b"\x1b[?2026$p"), "\x1b[?2026;2$y");
        assert_eq!(replies(b"\x1b[?2026h\x1b[?2026$p"), "\x1b[?2026;1$y");
        assert_eq!(replies(b"\x1b[?9999$p"), "\x1b[?9999;0$y");
    }

    #[test]
    fn focus_reporting_follows_the_program_request() {
        let mut e = fed(b"\x1b[?1004h");
        assert!(e.wants_focus_events());
        e.feed(b"\x1b[?1004l");
        assert!(!e.wants_focus_events());
    }

    #[test]
    fn clipboard_copy_is_passed_to_the_host_terminal() {
        let mut e = fed(b"\x1b]52;c;aGVsbG8=\x07");
        assert_eq!(e.take_host_output(), b"\x1b]52;c;aGVsbG8=\x1b\\");
        assert!(e.take_host_output().is_empty());
    }

    #[test]
    fn clipboard_read_request_is_refused() {
        let mut e = fed(b"\x1b]52;c;?\x07");
        assert!(e.take_host_output().is_empty());
        assert!(e.take_replies().is_empty());
    }

    #[test]
    fn desktop_notification_is_passed_to_the_host_terminal() {
        let mut e = fed(b"\x1b]9;Claude needs your input\x07");
        assert_eq!(e.take_host_output(), b"\x1b]9;Claude needs your input\x1b\\");
    }

    #[test]
    fn bell_is_reported_once_and_passed_to_the_host() {
        let mut e = fed(b"\x07");
        assert!(e.take_bell());
        assert!(!e.take_bell());
        assert_eq!(e.take_host_output(), b"\x07");
    }

    #[test]
    fn window_title_is_remembered() {
        assert_eq!(fed(b"\x1b]2;fix login bug\x07").title(), Some("fix login bug"));
        assert_eq!(emu().title(), None);
    }

    #[test]
    fn scrolling_back_shows_older_lines_and_stops_at_the_oldest() {
        let mut e = Emulator::new(3, 20, 100, HostColors::default());
        for i in 0..10 {
            e.feed(format!("line {i}\r\n").as_bytes());
        }
        assert!(e.screen().contents().contains("line 9"));
        e.scroll_by(4);
        assert_eq!(e.scrollback_offset(), 4);
        assert!(e.screen().contents().starts_with("line 4"), "{:?}", e.screen().contents());
        e.scroll_by(1000);
        assert_eq!(e.scrollback_offset(), 8);
        e.scroll_by(-1000);
        assert_eq!(e.scrollback_offset(), 0);
        e.scroll_by(5);
        e.scroll_to_bottom();
        assert_eq!(e.scrollback_offset(), 0);
    }

    #[test]
    fn resize_changes_the_screen_size() {
        let mut e = emu();
        e.resize(24, 100);
        assert_eq!(e.screen().size().0.get(), 24);
        assert_eq!(e.screen().size().1.get(), 100);
    }

    #[test]
    fn zero_size_is_clamped_instead_of_panicking() {
        let mut e = Emulator::new(0, 0, 0, HostColors::default());
        e.resize(0, 0);
        e.feed(b"x");
        assert_eq!(e.screen().contents(), "x");
    }
}
