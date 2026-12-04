//! Drawing: a tab line, the active agent's screen, the ALB prompt bar and a
//! status line. The prompt bar is one row until the message needs more;
//! then it grows upward over the bottom of the agent's screen, which keeps
//! its size.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};

use unicode_width::UnicodeWidthStr;

use crate::config::AgentKind;
use crate::prompt::PromptLine;
use crate::quota::{Health, Standing};

/// Where each part of the interface goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Areas {
    pub tabs: Rect,
    pub pane: Rect,
    pub prompt: Rect,
    pub status: Rect,
}

/// Columns of the prompt bar that hold the message: the label has its own,
/// and one is kept free so the cursor always has a place.
pub fn prompt_text_width(cols: u16) -> usize {
    usize::from(cols).saturating_sub(PROMPT_LABEL.chars().count() + 1).max(1)
}

/// The most rows the prompt bar grows to on a screen whose agent has
/// `pane_height` rows: a third of them, and never more than eight.
pub fn prompt_max_rows(pane_height: u16) -> usize {
    usize::from(pane_height / 3).clamp(1, 8)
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

/// What an agent that is not on screen is up to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TabNote {
    #[default]
    Quiet,
    /// `↻` at work.
    Working,
    /// `?` waiting for an answer from the user.
    Asking,
    /// `✓` finished since the tab was last looked at.
    Finished,
}

pub struct TabView {
    /// The agent, with its model when alb knows it: `claude·sonnet`.
    pub name: String,
    /// The agent's name alone, as alb's own lines write it.
    pub agent: String,
    /// Whose CLI it is, which gives it its colour.
    pub kind: AgentKind,
    pub mark: TabMark,
    /// The agent program is running.
    pub running: bool,
    /// The agent rang the bell or sent a notification while out of view.
    pub attention: bool,
    /// Out of quota (`◐`) or in need of a login (`✗`).
    pub health: Health,
    /// What it is doing while another tab is on screen.
    pub note: TabNote,
}

/// One subscription in the readout at the right of the tab line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Usage {
    /// Whose it is, which gives the label its colour.
    pub kind: AgentKind,
    /// `claude`, or `agy gemini` for one family of an agent's models.
    pub label: String,
    /// How full its fullest window is, in percent.
    pub used: u8,
    pub standing: Standing,
}

impl Usage {
    /// The figure behind a gauge of one cell that fills as quota is used:
    /// `▅ 55%`.
    fn figure(&self) -> String {
        const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        let level = (usize::from(self.used.min(100)) * 7 + 50) / 100;
        format!("{} {}%", LEVELS[level], self.used)
    }
}

/// The colour an agent wears wherever alb names it: the colour of its maker.
/// These are numbers of the xterm table of 256 colours, which every terminal
/// shows alike. A terminal with a light background gets darker ones.
pub fn hue(kind: AgentKind, light: bool) -> Option<Color> {
    let (on_dark, on_light) = match kind {
        AgentKind::Claude => (173, 166),
        AgentKind::Codex => (36, 29),
        AgentKind::Agy => (75, 26),
        AgentKind::Gemini => (141, 92),
        AgentKind::Other => return None,
    };
    Some(Color::Indexed(if light { on_light } else { on_dark }))
}

/// Black, whatever the terminal's theme calls black: the letters on a tab
/// that is filled with a colour.
const INK: Color = Color::Indexed(16);

/// One wording of the readout as plain text.
pub fn usage_words(items: &[Usage]) -> String {
    items.iter().map(|item| format!("{} {}", item.label, item.figure())).collect::<Vec<_>>().join(" · ")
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
    /// Right side of the status line: key reminders, joined by " · " with
    /// the most useful first. The last ones go when the line is short.
    pub hint: String,
    /// Right side of the tab line: how much of each subscription is used.
    /// The longest wording first; the first one that fits is shown.
    pub usage: Vec<Vec<Usage>>,
    /// The terminal alb runs in has a light background.
    pub light: bool,
    /// Shown dim in the prompt bar while nothing is typed there: where
    /// typing goes right now.
    pub placeholder: String,
}

/// What `draw` put where, for mouse clicks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Drawn {
    /// `areas.prompt` is the bar as drawn, with every row it grew to.
    pub areas: Areas,
    pub tab_hitboxes: Vec<Rect>,
    /// Where the text cursor was placed, if it is shown.
    pub cursor: Option<Position>,
}

pub fn draw(frame: &mut Frame, view: &View) -> Drawn {
    let mut areas = layout(frame.area());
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
            let names = names(view);
            let (x, right) = (areas.pane.x + 1, areas.pane.right());
            for (i, line) in lines.iter().enumerate().take(usize::from(areas.pane.height)) {
                let y = areas.pane.y + i as u16;
                match i {
                    0 => _ = put(buf, x, y, right, line, Style::new().add_modifier(Modifier::BOLD)),
                    _ => draw_page_line(buf, x, y, right, line, &names),
                }
            }
        }
    }

    let (prompt_area, prompt_cursor) = draw_prompt(view, areas.prompt, areas.pane, buf);
    areas.prompt = prompt_area;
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
        // The tab on screen is filled with its agent's colour. It is the one
        // loud thing in alb's lines: it says which agent is listening.
        let filled = active.then(|| match hue(tab.kind, false) {
            Some(color) => Style::new().bg(color).fg(INK).add_modifier(Modifier::BOLD),
            None => Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
        });
        let worn = hue(tab.kind, view.light).map_or(Style::new(), |color| Style::new().fg(color));
        let name_style = match (filled, tab.attention, tab.running) {
            (Some(filled), ..) => filled,
            (None, true, _) => Style::new().fg(Color::Yellow),
            (None, false, true) => worn,
            (None, false, false) => worn.add_modifier(Modifier::DIM),
        };
        let (mark, mark_style) = match (tab.health, tab.note) {
            (Health::NeedsLogin, _) => ("✗", Style::new().fg(Color::Red)),
            (Health::Cooling, _) => ("◐", Style::new().fg(Color::Yellow)),
            (Health::Ok, TabNote::Asking) if !active => {
                ("?", Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD))
            }
            (Health::Ok, TabNote::Working) if !active => ("↻", Style::new().fg(Color::Cyan)),
            (Health::Ok, TabNote::Finished) if !active => ("✓", Style::new().fg(Color::Green)),
            (Health::Ok, _) if tab.running => (if active { "●" } else { "○" }, Style::new().fg(Color::Green)),
            (Health::Ok, _) => (if active { "●" } else { "○" }, DIM),
        };
        x = put(buf, x, area.y, right, &format!(" {} ", tab.name), name_style);
        x = put(buf, x, area.y, right, mark, filled.unwrap_or(mark_style));
        x = put(buf, x, area.y, right, " ", filled.unwrap_or_default());
        hitboxes.push(Rect { x: start, y: area.y, width: x - start, height: 1 });
    }

    // Usage when anything is known, else the name and version. On a narrow
    // screen a shorter wording of the usage is better than none.
    let fits = |text: &str| {
        let corner_width = UnicodeWidthStr::width(text) as u16 + 1;
        (right.saturating_sub(x) > corner_width + 1).then(|| right - corner_width)
    };
    if view.usage.is_empty() {
        let name_and_version = concat!("alb ", env!("CARGO_PKG_VERSION"));
        if let Some(at) = fits(name_and_version) {
            put(buf, at, area.y, right, name_and_version, DIM);
        }
    }
    for items in &view.usage {
        let Some(mut at) = fits(&usage_words(items)) else { continue };
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                at = put(buf, at, area.y, right, " · ", DIM);
            }
            // Whose it is has the agent's colour. How it stands has the
            // figure's: quiet while all is well.
            let label = hue(item.kind, view.light).map_or(DIM, |color| Style::new().fg(color));
            at = put(buf, at, area.y, right, &item.label, label);
            at = put(buf, at, area.y, right, " ", Style::new());
            let figure = match item.standing {
                Standing::Fine => DIM,
                Standing::Early => Style::new().fg(Color::Yellow),
                Standing::Out => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            };
            at = put(buf, at, area.y, right, &item.figure(), figure);
        }
        break;
    }
    hitboxes
}

/// The agents by name, each with the colour it wears.
fn names<'a>(view: &'a View) -> Vec<(&'a str, Color)> {
    view.tabs.iter().filter_map(|tab| Some((tab.agent.as_str(), hue(tab.kind, view.light)?))).collect()
}

/// Writes a line of alb's own with every agent's name in that agent's
/// colour. A name with a model after it, `agy·claude-sonnet`, is one label
/// in the agent's colour, and so is a family of an agent's models after the
/// name: `agy claude`. What stands in brackets is the reason for something
/// and is written dim. Returns the next free column.
fn put_named(buf: &mut Buffer, x: u16, y: u16, right: u16, text: &str, base: Style, names: &[(&str, Color)]) -> u16 {
    let mut x = x;
    // The colour of the agent named by the word before, while a family of
    // its models may follow.
    let mut family_of: Option<Color> = None;
    let mut brackets = 0usize;
    for piece in text.split_inclusive(' ') {
        let word = piece.trim_end_matches(' ');
        if word.starts_with('(') {
            brackets += 1;
        }
        let style = if brackets > 0 { base.add_modifier(Modifier::DIM) } else { base };
        let lead = word.len() - word.trim_start_matches(['(', '@', '"', '\'']).len();
        let core = word[lead..].trim_end_matches([')', ',', '.', ':', ';', '!', '?', '"', '\'', '…']);
        let tail = &word[lead + core.len()..];
        let bare = names.iter().find(|(name, _)| core == *name).map(|(_, color)| *color);
        let labelled = names.iter().find_map(|(name, color)| {
            let rest = core.strip_prefix(name)?;
            (rest.starts_with('·') || rest == "'s").then_some(*color)
        });
        let color = match (bare, family_of) {
            (Some(_), Some(agent)) => Some(agent),
            _ => bare.or(labelled),
        };
        x = put(buf, x, y, right, &word[..lead], style);
        x = put(buf, x, y, right, core, color.map_or(style, |color| style.fg(color)));
        x = put(buf, x, y, right, tail, style);
        x = put(buf, x, y, right, &piece[word.len()..], style);
        family_of = if family_of.is_none() && tail.is_empty() { bare } else { None };
        if word.ends_with(')') {
            brackets = brackets.saturating_sub(1);
        }
    }
    x
}

/// One line of a page of alb's own, such as the usage page. What stands
/// before the first gap of two spaces is what the line is about, a key or
/// a subscription, and is bold. A bar has the colour of where its window is
/// heading, and so has what the line says about it.
fn draw_page_line(buf: &mut Buffer, x: u16, y: u16, right: u16, line: &str, names: &[(&str, Color)]) {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let body = &line[indent..];
    let gap = if indent <= 2 { body.find("  ").unwrap_or(0) } else { 0 };
    let mut at = put(buf, x, y, right, &line[..indent], Style::new());
    let (head, bold) = (&body[..gap], Style::new().add_modifier(Modifier::BOLD));
    // A subscription's row is its agent's all the way: `agy gemini`.
    let owner = names.iter().find(|(name, _)| head.split(' ').next() == Some(name)).map(|(_, color)| *color);
    at = match owner {
        Some(color) => put(buf, at, y, right, head, bold.fg(color)),
        None => put_named(buf, at, y, right, head, bold, names),
    };
    put_named(buf, at, y, right, &body[gap..], Style::new(), names);

    let column = |byte: usize| x + UnicodeWidthStr::width(&line[..byte]) as u16;
    let mut paint = |from: usize, style: Style| {
        let start = column(from).min(right);
        buf.set_style(Rect { x: start, y, width: column(line.len()).min(right) - start, height: 1 }, style);
    };
    let (early, used_up) = (line.find("runs out in ~"), line.find("out of quota for another"));
    if let Some(from) = early {
        paint(from, Style::new().fg(Color::Yellow));
    } else if let Some(from) = used_up {
        paint(from, Style::new().fg(Color::Red));
    } else if let Some(from) = line.find("on pace") {
        paint(from, Style::new().fg(Color::Green));
    } else if line.ends_with("will go unused") {
        paint(line.rfind("  ").map_or(0, |gap| gap + 2), DIM);
    }
    let full = line.contains('█') && !line.contains('░');
    let bar = match (early.is_some(), full) {
        (_, true) => Color::Red,
        (true, false) => Color::Yellow,
        (false, false) => Color::Green,
    };
    for at in x..column(line.len()).min(right) {
        match buf[(at, y)].symbol() {
            "█" => buf[(at, y)].set_style(Style::new().fg(bar)),
            "░" => buf[(at, y)].set_style(DIM),
            _ => &mut buf[(at, y)],
        };
    }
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

/// Draws the prompt bar and returns the rows it took and where its cursor
/// belongs. `area` is the bar's own row. A message that needs more rows
/// gets them from the bottom of `pane`, up to a third of it.
fn draw_prompt(view: &View, area: Rect, pane: Rect, buf: &mut Buffer) -> (Rect, Option<Position>) {
    if area.height == 0 {
        return (area, None);
    }
    let right = area.right();
    let label_style = if view.prompt_focused { Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD) } else { DIM };

    if view.prompt.is_empty() {
        let x = put(buf, area.x, area.y, right, PROMPT_LABEL, label_style);
        let placeholder = clipped(&view.placeholder, usize::from(right.saturating_sub(x)));
        put_named(buf, x, area.y, right, &placeholder, DIM, &names(view));
        // The first character typed replaces the hint, so the cursor sits on it.
        return (area, (view.prompt_focused && x < right).then_some(Position::new(x, area.y)));
    }

    let rows = view.prompt.rows(prompt_text_width(area.width));
    let (cursor_row, cursor_col) = view.prompt.cursor_in(&rows);
    // Rows above the bar's own are borrowed from the agent's screen.
    let shown = rows.len().min(prompt_max_rows(pane.height)).min(usize::from(pane.height) + 1).max(1);
    // Keep the row with the cursor in view.
    let first = if cursor_row >= shown { cursor_row + 1 - shown } else { 0 };
    let grown = Rect { x: area.x, y: area.y + 1 - shown as u16, width: area.width, height: shown as u16 };
    for y in grown.y..grown.bottom() {
        for x in grown.x..right {
            buf[(x, y)].reset();
        }
    }

    let text_style = if view.prompt_focused { Style::new() } else { DIM };
    let indent = PROMPT_LABEL.chars().count() as u16;
    for (i, row) in rows.iter().skip(first).take(shown).enumerate() {
        let y = grown.y + i as u16;
        // Arrows in the margin say there is more of the message out of view.
        let more_above = i == 0 && first > 0;
        let more_below = i + 1 == shown && first + shown < rows.len();
        match (i, more_above, more_below) {
            (0, false, _) => put(buf, area.x, y, right, PROMPT_LABEL, label_style),
            (0, true, _) => put(buf, area.x, y, right, "alb ↑ ", label_style),
            (_, _, true) => put(buf, area.x, y, right, "    ↓ ", DIM),
            _ => area.x,
        };
        put(buf, area.x + indent, y, right, &view.prompt.shown(*row), text_style);
    }
    let cursor_x = area.x + indent + cursor_col as u16;
    let cursor_y = grown.y + (cursor_row - first) as u16;
    (grown, (cursor_x < right).then_some(Position::new(cursor_x, cursor_y)))
}

/// `text` if it fits in `width` columns, else its start with `…` at the cut.
fn clipped(text: &str, width: usize) -> std::borrow::Cow<'_, str> {
    if UnicodeWidthStr::width(text) <= width {
        return text.into();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let wide = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + wide + 1 > width {
            break;
        }
        out.push(c);
        used += wide;
    }
    if width > 0 {
        out.push('…');
    }
    out.into()
}

fn draw_status(view: &View, area: Rect, buf: &mut Buffer) {
    if area.height == 0 {
        return;
    }
    let right = area.right();
    let style = if view.status_is_notice { Style::new().fg(Color::Yellow) } else { Style::new() };
    let names = names(view);
    let end = put_named(buf, area.x, area.y, right, &clipped(&view.status, usize::from(area.width)), style, &names);
    // The reminders are parts joined by a dot, the most useful first. As
    // many of them are shown as there is room for.
    let mut hint = view.hint.as_str();
    while !hint.is_empty() {
        let hint_width = UnicodeWidthStr::width(hint) as u16;
        if right.saturating_sub(end) >= hint_width + 2 {
            put_named(buf, right - hint_width, area.y, right, hint, DIM, &names);
            break;
        }
        hint = hint.rfind(" · ").map_or("", |cut| &hint[..cut]);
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
                agent: "claude".into(),
                kind: AgentKind::Claude,
                mark: TabMark::Active,
                running: true,
                attention: false,
                health: Health::Ok,
                note: TabNote::Quiet,
            },
            TabView {
                name: "codex".into(),
                agent: "codex".into(),
                kind: AgentKind::Codex,
                mark: TabMark::Idle,
                running: true,
                attention: false,
                health: Health::Ok,
                note: TabNote::Quiet,
            },
            TabView {
                name: "agy".into(),
                agent: "agy".into(),
                kind: AgentKind::Agy,
                mark: TabMark::Idle,
                running: false,
                attention: false,
                health: Health::Ok,
                note: TabNote::Quiet,
            },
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
            usage: Vec::new(),
            light: false,
            placeholder: String::new(),
        }
    }

    /// The column at which `needle` begins in row `y`.
    fn col_of(buf: &Buffer, y: u16, needle: &str) -> u16 {
        let row = row_text(buf, y);
        let at = row.find(needle).unwrap_or_else(|| panic!("{needle:?} is not in {row:?}"));
        row[..at].chars().count() as u16
    }

    /// The one colour the letters of these cells have.
    fn fg_span(buf: &Buffer, y: u16, x: u16, width: u16) -> Color {
        let first = buf[(x, y)].fg;
        for at in x..x + width {
            assert_eq!(buf[(at, y)].fg, first, "column {at} of {:?}", row_text(buf, y));
        }
        first
    }

    fn fg(buf: &Buffer, y: u16, needle: &str) -> Color {
        fg_span(buf, y, col_of(buf, y, needle), needle.chars().count() as u16)
    }

    /// True when every cell of `needle` is written this way.
    fn has(buf: &Buffer, y: u16, needle: &str, modifier: Modifier) -> bool {
        let x = col_of(buf, y, needle);
        (x..x + needle.chars().count() as u16).all(|at| buf[(at, y)].modifier.contains(modifier))
    }

    fn item(kind: AgentKind, label: &str, used: u8, standing: Standing) -> Usage {
        Usage { kind, label: label.into(), used, standing }
    }

    #[test]
    fn the_tab_on_screen_is_filled_with_the_colour_of_its_agent() {
        let e = emu(5, 60, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        let (buf, _) = draw_view(&v, 60, 8);
        // claude is on screen: dark letters on Claude's colour, mark and all
        let at = col_of(&buf, 0, " claude ● ");
        for x in at..at + 10 {
            assert_eq!((buf[(x, 0)].bg, buf[(x, 0)].fg), (Color::Indexed(173), Color::Indexed(16)), "column {x}");
        }
        assert!(has(&buf, 0, "claude", Modifier::BOLD));
        // the others wear their colour as letters, fainter when not running
        assert_eq!(fg(&buf, 0, "codex"), Color::Indexed(36));
        assert_eq!(fg(&buf, 0, "agy"), Color::Indexed(75));
        assert!(has(&buf, 0, "agy", Modifier::DIM) && !has(&buf, 0, "codex", Modifier::DIM));
        assert_eq!(buf[(col_of(&buf, 0, "codex"), 0)].bg, Color::Reset);

        // on a light background the letters are darker
        v.light = true;
        let (buf, _) = draw_view(&v, 60, 8);
        assert_eq!(fg(&buf, 0, "codex"), Color::Indexed(29));

        // a program alb does not know has no colour of its own
        v.tabs[0].kind = AgentKind::Other;
        let (buf, _) = draw_view(&v, 60, 8);
        assert!(has(&buf, 0, " claude ● ", Modifier::REVERSED | Modifier::BOLD));
    }

    #[test]
    fn usage_has_a_gauge_and_the_colour_of_how_it_stands() {
        let e = emu(5, 90, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.usage = vec![vec![
            item(AgentKind::Claude, "claude", 18, Standing::Early),
            item(AgentKind::Codex, "codex", 55, Standing::Fine),
            item(AgentKind::Agy, "agy gemini", 100, Standing::Out),
        ]];
        let (buf, _) = draw_view(&v, 90, 8);
        let row = row_text(&buf, 0);
        assert!(row.trim_end().ends_with("claude ▂ 18% · codex ▅ 55% · agy gemini █ 100%"), "{row:?}");
        // whose it is: the label, in the agent's colour, family and all
        assert_eq!(fg_span(&buf, 0, col_of(&buf, 0, "claude ▂"), 6), Color::Indexed(173));
        assert_eq!(fg_span(&buf, 0, col_of(&buf, 0, "gemini"), 6), Color::Indexed(75));
        // how it stands: the figure. Amber when it will run out early, red
        // when it is used up, quiet otherwise.
        assert_eq!(fg(&buf, 0, "▂ 18%"), Color::Yellow);
        assert_eq!(fg(&buf, 0, "█ 100%"), Color::Red);
        assert!(has(&buf, 0, "▅ 55%", Modifier::DIM));
    }

    #[test]
    fn an_agent_has_its_colour_wherever_alb_names_it() {
        let e = emu(5, 100, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, true);
        v.status = "↵ build → codex (same conversation) · @claude keeps it here".into();
        v.hint = "/help · ctrl+\\ straight to agy".into();
        v.placeholder = "→ codex: fix the flaky test".into();
        let (buf, _) = draw_view(&v, 100, 8);
        assert_eq!(fg(&buf, 7, "codex"), Color::Indexed(36));
        assert_eq!(fg(&buf, 7, "claude"), Color::Indexed(173));
        assert_eq!(fg(&buf, 7, "agy"), Color::Indexed(75));
        assert_eq!(fg(&buf, 6, "codex"), Color::Indexed(36), "in the bar too");
        assert_eq!(fg(&buf, 7, "build"), Color::Reset);
        // the reason is the quiet part
        assert!(has(&buf, 7, "(same conversation)", Modifier::DIM) && !has(&buf, 7, "build", Modifier::DIM));

        // An agent with its model is one label, and so is one family of an
        // agent's models: all of it in the colour of the agent.
        v.status = "› routine → agy·claude-sonnet-5-5 (agy claude is 7% used)".into();
        let (buf, _) = draw_view(&v, 100, 8);
        assert_eq!(fg(&buf, 7, "agy·claude-sonnet-5-5"), Color::Indexed(75));
        assert_eq!(fg_span(&buf, 7, col_of(&buf, 7, "agy claude") + 4, 6), Color::Indexed(75));
    }

    #[test]
    fn a_page_of_albs_own_shows_what_matters_in_colour() {
        let prompt = PromptLine::default();
        let page = [
            "Usage",
            "",
            "claude        wk  ██░░░░░░░░░░   15%  resets in 6d 21h   runs out in ~13h",
            "codex         5h  ████░░░░░░░░   34%  resets in 1h 56m   ~44% will go unused",
            "agy gemini    out of quota for another 3d 15h",
            "              wk  ████████████  100%  resets in 3d 15h",
            "A new task    build → claude·sonnet (first choice for build work)",
            "  @codex fix the test   one task for that agent or model",
            "  ◐ ✗                   out of quota, needs a login",
        ];
        let v = view(Body::Panel(page.iter().map(|line| line.to_string()).collect()), &prompt, true);
        let (buf, _) = draw_view(&v, 90, 13);
        // the page starts on the second row of the screen
        let (claude, codex, gemini, full, task, key, marks) = (3, 4, 5, 6, 7, 8, 9);
        // what a row is about: bold, and an agent in its colour
        assert_eq!(fg(&buf, claude, "claude"), Color::Indexed(173));
        assert!(has(&buf, claude, "claude", Modifier::BOLD) && !has(&buf, claude, "resets", Modifier::BOLD));
        assert_eq!(fg(&buf, gemini, "gemini"), Color::Indexed(75));
        assert!(has(&buf, key, "@codex fix the test", Modifier::BOLD) && !has(&buf, key, "one task", Modifier::BOLD));
        // a bar has the colour of where its window is heading
        assert_eq!(fg(&buf, claude, "██"), Color::Yellow);
        assert_eq!(fg(&buf, codex, "████"), Color::Green);
        assert_eq!(fg(&buf, full, "████████████"), Color::Red);
        assert!(has(&buf, claude, "░░░░░░░░░░", Modifier::DIM));
        // and so has what is said about it
        assert_eq!(fg(&buf, claude, "runs out in ~13h"), Color::Yellow);
        assert!(has(&buf, codex, "~44% will go unused", Modifier::DIM));
        assert_eq!(fg(&buf, gemini, "out of quota for another 3d 15h"), Color::Red);
        assert_eq!(fg(&buf, task, "claude·sonnet"), Color::Indexed(173));
        assert!(has(&buf, task, "(first choice for build work)", Modifier::DIM));
        // words of the help page that only sound like a verdict stay plain
        assert_eq!(fg(&buf, marks, "out of quota, needs a login"), Color::Reset);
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
        v.usage = vec![vec![item(AgentKind::Codex, "codex", 41, Standing::Fine)]];
        let (buf, _) = draw_view(&v, 70, 8);
        assert!(row_text(&buf, 0).trim_end().ends_with("codex ▄ 41%"), "{:?}", row_text(&buf, 0));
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
    fn a_long_message_grows_the_bar_upward_and_the_agent_keeps_its_size() {
        let e = emu(8, 30, b"agent line");
        let mut prompt = PromptLine::default();
        prompt.insert_str("fix the flaky test in the parser and say why");
        let (buf, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, true), 30, 11);
        // 30 columns: 6 for the label, 1 kept for the cursor, 23 for text
        assert_eq!(row_text(&buf, 8).trim_end(), "alb › fix the flaky test in");
        assert_eq!(row_text(&buf, 9).trim_end(), "      the parser and say why");
        assert!(row_text(&buf, 10).starts_with("› claude · manual"), "the status line stays at the bottom");
        assert_eq!(drawn.areas.prompt, Rect::new(0, 8, 30, 2));
        assert_eq!(drawn.areas.pane, Rect::new(0, 1, 30, 8), "the agent's screen is covered, not resized");
        assert_eq!(drawn.cursor, Some(Position::new(6 + 22, 9)));
    }

    #[test]
    fn a_message_of_several_lines_is_shown_line_by_line() {
        let e = emu(12, 40, b"");
        let mut prompt = PromptLine::default();
        prompt.insert_str("first line\nsecond line\n\nlast");
        let (buf, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, true), 40, 15);
        assert_eq!(row_text(&buf, 10).trim_end(), "alb › first line");
        assert_eq!(row_text(&buf, 11).trim_end(), "      second line");
        assert_eq!(row_text(&buf, 12).trim_end(), "");
        assert_eq!(row_text(&buf, 13).trim_end(), "      last");
        assert_eq!(drawn.cursor, Some(Position::new(10, 13)));
    }

    #[test]
    fn a_message_taller_than_the_bar_may_grow_keeps_the_cursor_in_view() {
        // 9 rows for the agent: the bar may take 3 of them
        let e = emu(9, 40, b"");
        let mut prompt = PromptLine::default();
        prompt.insert_str("one\ntwo\nthree\nfour\nfive");
        let (buf, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, true), 40, 12);
        assert_eq!(drawn.areas.prompt.height, 3);
        assert_eq!(row_text(&buf, 8).trim_end(), "alb ↑ three", "the arrow says there is more above");
        assert_eq!(row_text(&buf, 10).trim_end(), "      five");

        prompt.up(40);
        prompt.up(40);
        prompt.up(40);
        prompt.up(40);
        let (buf, drawn) = draw_view(&view(Body::Screen(e.screen()), &prompt, true), 40, 12);
        assert_eq!(row_text(&buf, 8).trim_end(), "alb › one");
        assert_eq!(row_text(&buf, 10).trim_end(), "    ↓ three", "and one for more below");
        assert_eq!(drawn.cursor.map(|at| at.y), Some(8));
    }

    #[test]
    fn a_status_too_long_for_the_line_ends_in_an_ellipsis() {
        let e = emu(5, 30, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.status = "› build → codex (more quota left than claude, 88% used)".into();
        let (buf, _) = draw_view(&v, 30, 8);
        assert_eq!(row_text(&buf, 7), "› build → codex (more quota l…");
    }

    #[test]
    fn a_hint_too_long_for_the_line_keeps_its_first_parts() {
        let e = emu(5, 60, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.status = "› alb picks the agent".into();
        v.hint = "/help · ctrl+\\ straight to claude · tab next agent".into();
        let (buf, _) = draw_view(&v, 80, 8);
        assert!(row_text(&buf, 7).trim_end().ends_with("tab next agent"), "{:?}", row_text(&buf, 7));
        let (buf, _) = draw_view(&v, 60, 8);
        assert!(
            row_text(&buf, 7).trim_end().ends_with("  /help · ctrl+\\ straight to claude"),
            "{:?}",
            row_text(&buf, 7)
        );
        let (buf, _) = draw_view(&v, 40, 8);
        assert!(row_text(&buf, 7).trim_end().ends_with("  /help"), "{:?}", row_text(&buf, 7));
        let (buf, _) = draw_view(&v, 24, 8);
        assert_eq!(row_text(&buf, 7).trim_end(), "› alb picks the agent", "no room for any of it");
    }

    #[test]
    fn usage_is_worded_shorter_when_the_long_form_does_not_fit() {
        let e = emu(5, 60, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        let claude = item(AgentKind::Claude, "claude", 88, Standing::Fine);
        let all = vec![
            claude.clone(),
            item(AgentKind::Codex, "codex", 43, Standing::Fine),
            item(AgentKind::Agy, "agy claude", 52, Standing::Fine),
            item(AgentKind::Agy, "agy gemini", 100, Standing::Out),
        ];
        v.usage = vec![all, vec![claude]];
        let (buf, _) = draw_view(&v, 100, 8);
        assert!(row_text(&buf, 0).trim_end().ends_with("agy gemini █ 100%"), "{:?}", row_text(&buf, 0));
        let (buf, _) = draw_view(&v, 60, 8);
        assert!(row_text(&buf, 0).trim_end().ends_with("  claude ▇ 88%"), "{:?}", row_text(&buf, 0));
        assert!(!row_text(&buf, 0).contains("codex 43%"), "{:?}", row_text(&buf, 0));
    }

    #[test]
    fn a_tab_out_of_view_shows_what_its_agent_is_doing() {
        let e = emu(5, 60, b"");
        let prompt = PromptLine::default();
        let mut v = view(Body::Screen(e.screen()), &prompt, false);
        v.tabs[1].note = TabNote::Working;
        v.tabs[2].running = true;
        v.tabs[2].note = TabNote::Asking;
        let (buf, _) = draw_view(&v, 60, 8);
        assert!(row_text(&buf, 0).starts_with(" claude ● │ codex ↻ │ agy ? "), "{:?}", row_text(&buf, 0));
        v.tabs[1].note = TabNote::Finished;
        // the tab on screen needs no note: its agent is in plain sight
        v.tabs[0].note = TabNote::Working;
        let (buf, _) = draw_view(&v, 60, 8);
        assert!(row_text(&buf, 0).starts_with(" claude ● │ codex ✓ │ agy ? "), "{:?}", row_text(&buf, 0));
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
