//! Drawing: a tab line, the active agent's screen, the ALB prompt bar and a
//! status line.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

use unicode_width::UnicodeWidthStr;

use crate::prompt::PromptLine;
use crate::quota::Health;

/// Where each part of the interface goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Areas {
    pub tabs: Rect,
    pub pane: Rect,
    pub prompt: Rect,
    pub status: Rect,
}

/// Splits the terminal. The agent's screen gets every row the three
/// one-line bars do not need, and keeps a row even when the bars cannot fit.
pub fn layout(area: Rect) -> Areas {
    let h = area.height;
    let prompt_h = u16::from(h >= 2);
    let status_h = u16::from(h >= 3);
    let tabs_h = u16::from(h >= 4);
    let pane_h = h - prompt_h - status_h - tabs_h;
    let row = |y: u16, height: u16| Rect { x: area.x, y: area.y + y, width: area.width, height };
    Areas {
        tabs: row(0, tabs_h),
        pane: row(tabs_h, pane_h),
        prompt: row(tabs_h + pane_h, prompt_h),
        status: row(tabs_h + pane_h + prompt_h, status_h),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabMark {
    /// `●` the tab on screen.
    Active,
    /// `○` any other tab.
    Idle,
}

pub struct TabView {
    /// The agent, with its model when alb knows it: `claude·sonnet`.
    pub name: String,
    pub mark: TabMark,
    /// The agent program is running.
    pub running: bool,
    /// The agent rang the bell or sent a notification while out of view.
    pub attention: bool,
    /// Out of quota (`◐`) or in need of a login (`✗`).
    pub health: Health,
}

pub enum Body<'a> {
    Screen(&'a vt100::Screen),
    /// Shown in place of a screen, for example when a program is missing.
    Message(String),
    /// Lines of alb's own, such as the usage dashboard, from the top left.
    Panel(Vec<String>),
}

/// A stretch of text picked with the mouse, in zero-based (row, column)
/// positions inside the pane. Both ends are included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
}

impl Selection {
    /// The two ends in reading order.
    pub fn ordered(&self) -> ((u16, u16), (u16, u16)) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    pub fn contains(&self, row: u16, col: u16) -> bool {
        let (start, end) = self.ordered();
        (start..=end).contains(&(row, col))
    }
}

pub struct View<'a> {
    pub tabs: Vec<TabView>,
    pub body: Body<'a>,
    pub selection: Option<Selection>,
    pub prompt: &'a PromptLine,
    pub prompt_focused: bool,
    /// Left side of the status line: what is happening and why.
    pub status: String,
    /// The status is a short-lived message and should stand out.
    pub status_is_notice: bool,
    /// Right side of the status line: key reminders.
    pub hint: String,
    /// Right side of the tab line: how much of each subscription is used.
    pub usage: String,
    /// Shown dim in the prompt bar while nothing is typed there: where
    /// typing goes right now.
    pub placeholder: String,
}

/// What `draw` put where, for mouse clicks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Drawn {
    pub areas: Areas,
    pub tab_hitboxes: Vec<Rect>,
    /// Where the text cursor was placed, if it is shown.
    pub cursor: Option<Position>,
}

pub fn draw(frame: &mut Frame, view: &View) -> Drawn {
    let areas = layout(frame.area());
    let buf = frame.buffer_mut();

    let tab_hitboxes = draw_tabs(view, areas.tabs, buf);

    let mut cursor = None;
    match &view.body {
        Body::Screen(screen) => {
            let agent_cursor = render_screen(screen, areas.pane, buf);
            if !view.prompt_focused {
                cursor = agent_cursor;
            }
            if let Some(selection) = view.selection {
                for row in 0..areas.pane.height {
                    for col in 0..areas.pane.width {
                        if selection.contains(row, col) {
                            buf[(areas.pane.x + col, areas.pane.y + row)].modifier.toggle(Modifier::REVERSED);
                        }
                    }
                }
            }
        }
        Body::Message(text) => draw_message(text, areas.pane, buf),
        Body::Panel(lines) => {
            for (i, line) in lines.iter().enumerate().take(usize::from(areas.pane.height)) {
                let style = if i == 0 { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
                put(buf, areas.pane.x + 1, areas.pane.y + i as u16, areas.pane.right(), line, style);
            }
        }
    }

    let prompt_cursor = draw_prompt(view, areas.prompt, buf);
    if view.prompt_focused {
        cursor = prompt_cursor;
    }
    draw_status(view, areas.status, buf);

    if let Some(position) = cursor {
        frame.set_cursor_position(position);
    }
    Drawn { areas, tab_hitboxes, cursor }
}

const DIM: Style = Style::new().add_modifier(Modifier::DIM);
const PROMPT_LABEL: &str = "alb › ";

/// Writes `text` at (x, y), cut off at `right`. Returns the next free column.
fn put(buf: &mut Buffer, x: u16, y: u16, right: u16, text: &str, style: Style) -> u16 {
    if x >= right {
        return x;
    }
    buf.set_stringn(x, y, text, usize::from(right - x), style).0
}

fn draw_tabs(view: &View, area: Rect, buf: &mut Buffer) -> Vec<Rect> {
    let mut hitboxes = Vec::with_capacity(view.tabs.len());
    if area.height == 0 {
        return hitboxes;
    }
    let right = area.right();
    let mut x = area.x;
    for (i, tab) in view.tabs.iter().enumerate() {
        if i > 0 {
            x = put(buf, x, area.y, right, "│", DIM);
        }
        let start = x;
        let active = tab.mark == TabMark::Active;
        let name_style = match (active, tab.attention, tab.running) {
            (true, _, _) => Style::new().add_modifier(Modifier::BOLD),
            (false, true, _) => Style::new().fg(Color::Yellow),
            (false, false, true) => Style::new(),
            (false, false, false) => DIM,
        };
        let (mark, mark_style) = match tab.health {
            Health::NeedsLogin => ("✗", Style::new().fg(Color::Red)),
            Health::Cooling => ("◐", Style::new().fg(Color::Yellow)),
            Health::Ok if tab.running => (if active { "●" } else { "○" }, Style::new().fg(Color::Green)),
            Health::Ok => (if active { "●" } else { "○" }, DIM),
        };
        x = put(buf, x, area.y, right, &format!(" {} ", tab.name), name_style);
        x = put(buf, x, area.y, right, mark, mark_style);
        x = put(buf, x, area.y, right, " ", Style::new());
        hitboxes.push(Rect { x: start, y: area.y, width: x - start, height: 1 });
    }

    // Usage when anything is known, else the name and version.
    let corner = if view.usage.is_empty() {
        concat!("alb ", env!("CARGO_PKG_VERSION"), " ").to_string()
    } else {
        format!("{} ", view.usage)
    };
    let corner_width = UnicodeWidthStr::width(corner.as_str()) as u16;
    if right.saturating_sub(x) > corner_width + 1 {
        put(buf, right - corner_width, area.y, right, &corner, DIM);
    }
    hitboxes
}

fn draw_message(text: &str, area: Rect, buf: &mut Buffer) {
    let lines: Vec<&str> = text.lines().collect();
    let top = area.y + area.height.saturating_sub(lines.len() as u16) / 2;
    for (i, line) in lines.iter().enumerate() {
        let y = top + i as u16;
        if y >= area.bottom() {
            break;
        }
        let width = UnicodeWidthStr::width(*line).min(usize::from(area.width)) as u16;
        put(buf, area.x + (area.width - width) / 2, y, area.right(), line, DIM);
    }
}

/// Draws the prompt bar and returns where its cursor belongs.
fn draw_prompt(view: &View, area: Rect, buf: &mut Buffer) -> Option<Position> {
    if area.height == 0 {
        return None;
    }
    let right = area.right();
    let label_style = if view.prompt_focused { Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD) } else { DIM };
    let x = put(buf, area.x, area.y, right, PROMPT_LABEL, label_style);
    let room = usize::from(right.saturating_sub(x));

    if view.prompt.is_empty() {
        put(buf, x, area.y, right, &view.placeholder, DIM);
        // The first character typed replaces the hint, so the cursor sits on it.
        return (view.prompt_focused && x < right).then_some(Position::new(x, area.y));
    }
    let (shown, cursor_col) = view.prompt.view(room);
    put(buf, x, area.y, right, &shown, if view.prompt_focused { Style::new() } else { DIM });
    let cursor_x = x + cursor_col as u16;
    (cursor_x < right).then_some(Position::new(cursor_x, area.y))
}

fn draw_status(view: &View, area: Rect, buf: &mut Buffer) {
    if area.height == 0 {
        return;
    }
    let right = area.right();
    let style = if view.status_is_notice { Style::new().fg(Color::Yellow) } else { Style::new() };
    let end = put(buf, area.x, area.y, right, &view.status, style);
    let hint_width = UnicodeWidthStr::width(view.hint.as_str()) as u16;
    if right.saturating_sub(end) >= hint_width + 2 {
        put(buf, right - hint_width, area.y, right, &view.hint, DIM);
    }
}

/// Copies an agent's screen into the buffer and returns where its cursor is,
/// unless the cursor is hidden or the view is scrolled into history.
pub fn render_screen(screen: &vt100::Screen, area: Rect, buf: &mut Buffer) -> Option<Position> {
    let area = area.intersection(buf.area);
    let (rows, cols) = screen.size();
    let (height, width) = (area.height.min(rows.get()), area.width.min(cols.get()));

    for row in 0..height {
        for col in 0..width {
            let Some(cell) = screen.cell(row, col) else { continue };
            let target = &mut buf[(area.x + col, area.y + row)];
            target.reset();
            if cell.is_wide_continuation() {
                // Covered by the wide character in the column before.
                continue;
            }
            let cut_in_half = cell.is_wide() && col + 1 >= width;
            if cell.has_contents() && !cut_in_half {
                target.set_symbol(cell.contents());
            }
            target.set_style(cell_style(cell));
        }
    }

    if screen.hide_cursor() || screen.scrollback() > 0 {
        return None;
    }
    let (row, col) = screen.cursor_position();
    (row < height && col < width).then(|| Position::new(area.x + col, area.y + row))
}

fn cell_style(cell: &vt100::Cell) -> Style {
    let color = |c: vt100::Color| match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    };
    let mut modifier = Modifier::empty();
    modifier.set(Modifier::BOLD, cell.bold());
    modifier.set(Modifier::DIM, cell.dim());
    modifier.set(Modifier::ITALIC, cell.italic());
    modifier.set(Modifier::UNDERLINED, cell.underline());
    modifier.set(Modifier::REVERSED, cell.inverse());
    Style::new().fg(color(cell.fgcolor())).bg(color(cell.bgcolor())).add_modifier(modifier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::Health;
    use crate::term::{Emulator, HostColors};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn emu(rows: u16, cols: u16, bytes: &[u8]) -> Emulator {
        let mut e = Emulator::new(rows, cols, 100, HostColors::default());
        e.feed(bytes);
        e
    }

    fn row_text(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()
    }

    fn rendered(e: &Emulator, width: u16, height: u16) -> (Buffer, Option<Position>) {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        let cursor = render_screen(e.screen(), area, &mut buf);
        (buf, cursor)
    }

    #[test]
    fn layout_gives_the_agent_everything_but_three_rows() {
        let a = layout(Rect::new(0, 0, 80, 24));
        assert_eq!(a.tabs, Rect::new(0, 0, 80, 1));
        assert_eq!(a.pane, Rect::new(0, 1, 80, 21));
        assert_eq!(a.prompt, Rect::new(0, 22, 80, 1));
        assert_eq!(a.status, Rect::new(0, 23, 80, 1));
    }

    #[test]
    fn layout_drops_bars_before_the_agent_screen_when_the_terminal_is_tiny() {
        let a = layout(Rect::new(0, 0, 80, 2));
        assert_eq!(a.pane.height, 1);
        assert_eq!(a.prompt.height, 1);
        assert_eq!(a.tabs.height + a.status.height, 0);
        assert_eq!(layout(Rect::new(0, 0, 80, 1)).pane.height, 1);
        assert_eq!(layout(Rect::new(0, 0, 80, 0)).pane.height, 0);
    }

    #[test]
    fn screen_text_is_copied_cell_by_cell() {
        let (buf, _) = rendered(&emu(3, 10, b"hi\r\nthere"), 10, 3);
        assert_eq!(row_text(&buf, 0), "hi        ");
        assert_eq!(row_text(&buf, 1), "there     ");
    }

    #[test]
    fn colours_and_text_styles_are_kept() {
        let e = emu(2, 20, b"\x1b[1;3;4;31;44mR\x1b[0m\x1b[38;2;1;2;3mT\x1b[0m\x1b[7;2mI");
        let (buf, _) = rendered(&e, 20, 2);
        let r = &buf[(0, 0)];
        assert_eq!((r.fg, r.bg), (Color::Indexed(1), Color::Indexed(4)));
        assert!(r.modifier.contains(Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED));
        assert_eq!(buf[(1, 0)].fg, Color::Rgb(1, 2, 3));
        assert!(buf[(2, 0)].modifier.contains(Modifier::REVERSED | Modifier::DIM));
        assert_eq!(buf[(3, 0)].modifier, Modifier::empty());
    }

    #[test]
    fn background_colour_shows_on_cells_without_text() {
        let (buf, _) = rendered(&emu(2, 10, b"\x1b[42m\x1b[K"), 10, 2);
        assert_eq!(buf[(5, 0)].bg, Color::Indexed(2));
        assert_eq!(buf[(5, 0)].symbol(), " ");
    }

    #[test]
    fn wide_characters_take_two_columns() {
        let (buf, cursor) = rendered(&emu(2, 10, "한글a".as_bytes()), 10, 2);
        assert_eq!(buf[(0, 0)].symbol(), "한");
        assert_eq!(buf[(2, 0)].symbol(), "글");
        assert_eq!(buf[(4, 0)].symbol(), "a");
        assert_eq!(cursor, Some(Position::new(5, 0)));
    }

    #[test]
    fn cursor_is_reported_relative_to_the_area() {
        let e = emu(5, 20, b"ab\r\ncd");
        let area = Rect::new(3, 2, 20, 5);
        let mut buf = Buffer::empty(Rect::new(0, 0, 30, 10));
        assert_eq!(render_screen(e.screen(), area, &mut buf), Some(Position::new(5, 3)));
        assert_eq!(buf[(3, 2)].symbol(), "a");
    }

    #[test]
    fn hidden_cursor_is_not_reported() {
        let (_, cursor) = rendered(&emu(2, 10, b"x\x1b[?25l"), 10, 2);
        assert_eq!(cursor, None);
    }

    #[test]
    fn cursor_is_not_reported_while_looking_at_history() {
        let mut e = emu(2, 10, b"1\r\n2\r\n3\r\n4");
        e.scroll_by(1);
        let (buf, cursor) = rendered(&e, 10, 2);
        assert_eq!(cursor, None);
        assert_eq!(row_text(&buf, 0).trim(), "2");
    }

    #[test]
    fn an_area_smaller_than_the_screen_is_clipped() {
        let (buf, cursor) = rendered(&emu(5, 20, b"abcdefgh\r\n\r\n\r\n\r\nlast"), 4, 2);
        assert_eq!(row_text(&buf, 0), "abcd");
        assert_eq!(cursor, None);
    }

    #[test]
    fn selection_ends_are_put_in_reading_order() {
        let s = Selection { anchor: (4, 2), head: (1, 7) };
        assert_eq!(s.ordered(), ((1, 7), (4, 2)));
        let same_row = Selection { anchor: (1, 9), head: (1, 3) };
        assert_eq!(same_row.ordered(), ((1, 3), (1, 9)));
    }

    #[test]
    fn selection_covers_whole_rows_between_its_ends() {
        let s = Selection { anchor: (1, 5), head: (3, 2) };
        assert!(!s.contains(1, 4));
        assert!(s.contains(1, 5));
        assert!(s.contains(1, 79));
        assert!(s.contains(2, 0));
        assert!(s.contains(3, 2));
        assert!(!s.contains(3, 3));
        assert!(!s.contains(0, 9));
    }

    fn draw_view(view: &View, width: u16, height: u16) -> (Buffer, Drawn) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut drawn = Drawn::default();
        terminal.draw(|f| drawn = draw(f, view)).unwrap();
        (terminal.backend().buffer().clone(), drawn)
    }

    fn three_tabs() -> Vec<TabView> {
        vec![
            TabView {
                name: "claude".into(),
                mark: TabMark::Active,
                running: true,
                attention: false,
                health: Health::Ok,
            },
            TabView { name: "codex".into(), mark: TabMark::Idle, running: true, attention: false, health: Health::Ok },
            TabView { name: "agy".into(), mark: TabMark::Idle, running: false, attention: false, health: Health::Ok },
        ]
    }

    fn view<'a>(body: Body<'a>, prompt: &'a PromptLine, prompt_focused: bool) -> View<'a> {
        View {
            tabs: three_tabs(),
            body,
            selection: None,
            prompt,
            prompt_focused,
            status: "› claude · manual".into(),
            status_is_notice: false,
            hint: "ctrl+\\ prompt".into(),
            usage: String::new(),
            placeholder: String::new(),
        }
    }

    #[test]
    fn whole_screen_has_tabs_agent_prompt_and_status() {
        let e = emu(5, 50, b"agent says hi");
        let prompt = PromptLine::default();
        let (buf, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, false), 50, 8);
        assert!(row_text(&buf, 0).starts_with(" claude ● │ codex ○ │ agy ○ "), "{:?}", row_text(&buf, 0));
        assert!(row_text(&buf, 1).starts_with("agent says hi"));
        assert!(row_text(&buf, 6).starts_with("alb › "), "{:?}", row_text(&buf, 6));
        assert!(row_text(&buf, 7).starts_with("› claude · manual"));
        assert!(row_text(&buf, 7).trim_end().ends_with("ctrl+\\ prompt"));
        assert_eq!(drawn.areas.pane, Rect::new(0, 1, 50, 5));
    }

    #[test]
    fn cursor_sits_in_the_agent_screen_while_the_agent_has_focus() {
        let e = emu(5, 50, b"abc");
        let prompt = PromptLine::default();
        let (_, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, false), 50, 8);
        assert_eq!(drawn.cursor, Some(Position::new(3, 1)));
    }

    #[test]
    fn cursor_sits_in_the_prompt_bar_while_it_has_focus() {
        let e = emu(5, 50, b"abc");
        let mut prompt = PromptLine::default();
        prompt.insert_str("한글");
        let (buf, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, true), 50, 8);
        assert!(row_text(&buf, 6).starts_with("alb › 한 글 "), "{:?}", row_text(&buf, 6));
        assert_eq!(drawn.cursor, Some(Position::new(6 + 4, 6)));
    }

    #[test]
    fn an_empty_prompt_bar_says_where_typing_goes() {
        let e = emu(5, 60, b"abc");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.placeholder = "claude is asking".into();
        let (buf, drawn) = draw_view(&v, 60, 8);
        assert!(row_text(&buf, 6).starts_with("alb › claude is asking"), "{:?}", row_text(&buf, 6));
        assert_eq!(drawn.cursor, Some(Position::new(3, 1)), "the cursor stays with the agent");

        v.prompt_focused = true;
        v.placeholder = "type a task".into();
        let (buf, drawn) = draw_view(&v, 60, 8);
        assert!(row_text(&buf, 6).starts_with("alb › type a task"), "{:?}", row_text(&buf, 6));
        assert_eq!(drawn.cursor, Some(Position::new(6, 6)), "typing starts where the hint is");

        let mut typed = PromptLine::default();
        typed.insert_str("hi");
        let v = View { prompt: &typed, ..v };
        let (buf, _) = draw_view(&v, 60, 8);
        assert!(row_text(&buf, 6).starts_with("alb › hi  "), "{:?}", row_text(&buf, 6));
    }

    #[test]
    fn tabs_show_when_an_agent_is_out_of_quota_or_needs_a_login() {
        let e = emu(5, 60, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.tabs[1].health = Health::Cooling;
        v.tabs[2].health = Health::NeedsLogin;
        let (buf, _) = draw_view(&v, 60, 8);
        assert!(row_text(&buf, 0).starts_with(" claude ● │ codex ◐ │ agy ✗ "), "{:?}", row_text(&buf, 0));
    }

    #[test]
    fn known_usage_is_shown_at_the_right_of_the_tab_line() {
        let e = emu(5, 70, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.usage = "codex 5h 22% · wk 41%".into();
        let (buf, _) = draw_view(&v, 70, 8);
        assert!(row_text(&buf, 0).trim_end().ends_with("codex 5h 22% · wk 41%"), "{:?}", row_text(&buf, 0));
        assert!(!row_text(&buf, 0).contains("alb 0."), "usage replaces the name and version");
    }

    #[test]
    fn each_tab_can_be_clicked() {
        let e = emu(5, 50, b"");
        let prompt = PromptLine::default();
        let (buf, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, false), 50, 8);
        assert_eq!(drawn.tab_hitboxes.len(), 3);
        let label = |r: Rect| (r.x..r.x + r.width).map(|x| buf[(x, 0)].symbol().to_string()).collect::<String>();
        assert_eq!(label(drawn.tab_hitboxes[0]), " claude ● ");
        assert_eq!(label(drawn.tab_hitboxes[1]), " codex ○ ");
        assert_eq!(label(drawn.tab_hitboxes[2]), " agy ○ ");
    }

    #[test]
    fn a_message_replaces_the_agent_screen_when_there_is_none() {
        let prompt = PromptLine::default();
        let v = view(Body::Message("codex is not installed".into()), &prompt, false);
        let (buf, drawn) = draw_view(&v, 50, 8);
        let all: String = (0..8).map(|y| row_text(&buf, y)).collect();
        assert!(all.contains("codex is not installed"));
        assert_eq!(drawn.cursor, None);
    }

    #[test]
    fn a_panel_is_drawn_from_the_top_left_of_the_agent_area() {
        let prompt = PromptLine::default();
        let v = view(Body::Panel(vec!["Usage".into(), "".into(), "claude  5h  78%".into()]), &prompt, false);
        let (buf, drawn) = draw_view(&v, 50, 8);
        assert!(row_text(&buf, 1).starts_with(" Usage"), "{:?}", row_text(&buf, 1));
        assert!(row_text(&buf, 3).starts_with(" claude  5h  78%"), "{:?}", row_text(&buf, 3));
        assert_eq!(drawn.cursor, None);
    }

    #[test]
    fn selected_cells_are_shown_reversed() {
        let e = emu(5, 50, b"select me");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.selection = Some(Selection { anchor: (0, 0), head: (0, 5) });
        let (buf, _) = draw_view(&v, 50, 8);
        assert!(buf[(0, 1)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(5, 1)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(6, 1)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn long_status_wins_over_the_hint_when_both_do_not_fit() {
        let e = emu(5, 30, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.status = "claude exited (code 1) · Enter".into();
        let (buf, _) = draw_view(&v, 30, 8);
        assert_eq!(row_text(&buf, 7), "claude exited (code 1) · Enter");
    }
}
