//! The ALB prompt bar: a small editor for a message of one or more lines,
//! and the rules for what a submitted message means.

use unicode_width::UnicodeWidthChar;

/// Text typed into the ALB prompt bar, with a cursor.
#[derive(Clone, Debug, Default)]
pub struct PromptLine {
    text: String,
    /// Byte offset of the cursor inside `text`, always on a char boundary.
    cursor: usize,
    /// The column the up and down arrows are heading for. A run of them
    /// keeps to it across rows that are too short to reach it.
    goal: Option<usize>,
}

/// One row of the prompt bar as it is drawn: the bytes `start..end` of the
/// text. A long line is wrapped into several rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub start: usize,
    pub end: usize,
}

/// Columns a character takes in the bar. A tab is drawn as four spaces.
fn cols(c: char) -> usize {
    if c == '\t' { 4 } else { c.width().unwrap_or(0) }
}

impl PromptLine {
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn insert_char(&mut self, c: char) {
        self.goal = None;
        let c = if c == '\r' { '\n' } else { c };
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }
    /// Puts pasted text at the cursor. Every kind of line ending becomes a
    /// plain new line.
    pub fn insert_str(&mut self, s: &str) {
        self.goal = None;
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }
    pub fn backspace(&mut self) {
        self.goal = None;
        if let Some(prev) = self.prev_boundary() {
            self.text.replace_range(prev..self.cursor, "");
            self.cursor = prev;
        }
    }
    pub fn delete(&mut self) {
        self.goal = None;
        if let Some(next) = self.next_boundary() {
            self.text.replace_range(self.cursor..next, "");
        }
    }
    pub fn left(&mut self) {
        self.goal = None;
        if let Some(prev) = self.prev_boundary() {
            self.cursor = prev;
        }
    }
    pub fn right(&mut self) {
        self.goal = None;
        if let Some(next) = self.next_boundary() {
            self.cursor = next;
        }
    }
    /// To the start of the line the cursor is on.
    pub fn home(&mut self) {
        self.goal = None;
        self.cursor = self.line_start();
    }
    /// To the end of the line the cursor is on.
    pub fn end(&mut self) {
        self.goal = None;
        self.cursor = self.line_end();
    }
    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }
    fn line_end(&self) -> usize {
        self.text[self.cursor..].find('\n').map_or(self.text.len(), |i| self.cursor + i)
    }
    pub fn delete_word_back(&mut self) {
        self.goal = None;
        let before = &self.text[..self.cursor];
        let word_end = before.trim_end().len();
        let start = before[..word_end]
            .rfind(char::is_whitespace)
            .map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }
    /// Removes the line up to the cursor. At the start of a line it joins
    /// the line to the one before.
    pub fn kill_to_start(&mut self) {
        self.goal = None;
        let mut start = self.line_start();
        if start == self.cursor && start > 0 {
            start -= 1;
        }
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }
    /// Removes the rest of the line. At the end of a line it joins the
    /// next line to this one.
    pub fn kill_to_end(&mut self) {
        self.goal = None;
        let mut end = self.line_end();
        if end == self.cursor && end < self.text.len() {
            end += 1;
        }
        self.text.replace_range(self.cursor..end, "");
    }
    pub fn clear(&mut self) {
        self.goal = None;
        self.text.clear();
        self.cursor = 0;
    }
    /// Replaces the whole line and puts the cursor at the end.
    pub fn set(&mut self, s: &str) {
        self.goal = None;
        self.text = s.to_string();
        self.cursor = self.text.len();
    }
    /// Returns the text and leaves the line empty.
    pub fn take(&mut self) -> String {
        self.goal = None;
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }
    /// The text as rows no wider than `width` columns. A line breaks
    /// between words where it can and inside a word where it must.
    pub fn rows(&self, width: usize) -> Vec<Row> {
        let width = width.max(1);
        let mut rows = Vec::new();
        let mut line_start = 0;
        for line in self.text.split('\n') {
            let mut row_start = 0;
            let mut used = 0;
            // Just after the last space in this row: where a word begins
            // that can be moved down whole.
            let mut word_start = None;
            for (i, c) in line.char_indices() {
                let wide = cols(c);
                if used + wide > width && i > row_start {
                    let cut = word_start.filter(|at| *at > row_start).unwrap_or(i);
                    rows.push(Row { start: line_start + row_start, end: line_start + cut });
                    used = line[cut..i].chars().map(cols).sum();
                    row_start = cut;
                    word_start = None;
                }
                used += wide;
                if c == ' ' {
                    word_start = Some(i + 1);
                }
            }
            rows.push(Row { start: line_start + row_start, end: line_start + line.len() });
            line_start += line.len() + 1;
        }
        rows
    }

    /// The row the cursor is on and its column there.
    pub fn cursor_in(&self, rows: &[Row]) -> (usize, usize) {
        // Where one row ends and the next begins without a line break
        // between them, the cursor is shown at the start of the next.
        let row = rows.iter().rposition(|row| row.start <= self.cursor).unwrap_or(0);
        let start = rows.get(row).map_or(0, |row| row.start);
        (row, self.text[start..self.cursor].chars().map(cols).sum())
    }

    /// What a row shows: its text with tabs as spaces.
    pub fn shown(&self, row: Row) -> String {
        let mut out = String::new();
        for c in self.text[row.start..row.end].chars() {
            match c {
                '\t' => out.push_str("    "),
                c if c.is_control() => {}
                c => out.push(c),
            }
        }
        out
    }

    /// Moves the cursor one row up. False when it is on the first row.
    pub fn up(&mut self, width: usize) -> bool {
        let rows = self.rows(width);
        let (row, col) = self.cursor_in(&rows);
        if row == 0 {
            return false;
        }
        let goal = *self.goal.get_or_insert(col);
        self.cursor = self.offset_in(&rows, row - 1, goal);
        true
    }

    /// Moves the cursor one row down. False when it is on the last row.
    pub fn down(&mut self, width: usize) -> bool {
        let rows = self.rows(width);
        let (row, col) = self.cursor_in(&rows);
        if row + 1 >= rows.len() {
            return false;
        }
        let goal = *self.goal.get_or_insert(col);
        self.cursor = self.offset_in(&rows, row + 1, goal);
        true
    }

    /// The place in `rows[row]` nearest to column `col`.
    fn offset_in(&self, rows: &[Row], row: usize, col: usize) -> usize {
        let Row { start, end } = rows[row];
        let mut used = 0;
        let mut at = start;
        let mut last = start;
        for (i, c) in self.text[start..end].char_indices() {
            if used + cols(c) > col {
                break;
            }
            used += cols(c);
            last = start + i;
            at = start + i + c.len_utf8();
        }
        // A wrapped row ends where the next one begins, and that place is
        // drawn on the next row. Stay on this one.
        let wrapped = rows.get(row + 1).is_some_and(|next| next.start == end);
        if wrapped && at == end && end > start { last } else { at }
    }

    /// The word being typed when the message so far is one word that
    /// begins with `/` or `@`, with the cursor at its end: a name alb can
    /// list matches for and complete.
    pub fn naming(&self) -> Option<&str> {
        let one_word = !self.text.contains(char::is_whitespace) && self.cursor == self.text.len();
        (one_word && self.text.starts_with(['/', '@'])).then_some(self.text.as_str())
    }

    fn prev_boundary(&self) -> Option<usize> {
        self.text[..self.cursor].char_indices().next_back().map(|(i, _)| i)
    }
    fn next_boundary(&self) -> Option<usize> {
        self.text[self.cursor..].chars().next().map(|c| self.cursor + c.len_utf8())
    }
}

/// Who the user asked for by name in front of a task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Agent(String),
    Model(String),
}

/// What a line submitted from the ALB prompt bar asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Submission {
    Empty,
    /// Work for an agent. `target` is set when the line began with `@agent`
    /// or `@model`.
    Task {
        target: Option<Target>,
        text: String,
    },
    /// Show another tab. Holds an agent name or a 1-based tab number.
    SwitchTab(String),
    /// `/tab` on its own: show the next tab.
    NextTab,
    Quit,
    Restart,
    Help,
    /// `/mouse`, `/mouse on`, `/mouse off`.
    Mouse(Option<bool>),
    /// `/pin <agent>`: send every task there until `/unpin`.
    Pin(String),
    /// `/pin` on its own: pin the agent on screen.
    PinHere,
    Unpin,
    /// `/usage`: show the usage dashboard.
    Usage,
    /// `/loop every 10m: <task>`: run a task in the background on a timer.
    Loop {
        every_secs: u64,
        task: String,
    },
    /// `/loop stop L1`
    LoopStop(String),
    /// `/loops`: list the background loops.
    Loops,
    /// A command that belongs to ALB but arrives in a later stage.
    NotYet(&'static str),
}

/// alb's own commands and what each does, in the order they are listed
/// while one is being typed.
pub const COMMANDS: [(&str, &str); 10] = [
    ("/usage", "how much of each subscription is used"),
    ("/tab", "the next tab, or /tab <name>"),
    ("/pin", "stay with this agent, or /pin <name>"),
    ("/unpin", "let alb choose the agent again"),
    ("/loop", "/loop every 10m: <task> runs it on a timer"),
    ("/loops", "the background loops"),
    ("/mouse", "mouse on or off"),
    ("/restart", "start this tab's agent again"),
    ("/help", "keys and commands"),
    ("/quit", "leave alb"),
];

/// True when a message is a command for a CLI and not for alb to route: one
/// word after a slash, or a line for its shell. A file path dropped into
/// the bar begins with a slash too, and is ordinary text.
pub fn is_cli_command(text: &str) -> bool {
    let first = text.split_whitespace().next().unwrap_or("");
    is_shell_line(text) || first.strip_prefix('/').is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

/// True when a message is a line for a CLI's shell mode: it begins with
/// an exclamation mark and something follows.
pub fn is_shell_line(text: &str) -> bool {
    text.trim_start().strip_prefix('!').is_some_and(|command| !command.trim().is_empty())
}

/// True when a line that begins with a slash is one of alb's own commands.
pub fn is_own_command(input: &str, agents: &[String], models: &[String]) -> bool {
    input.trim_start().starts_with('/')
        && !matches!(parse_submission(input, agents, models), Submission::Task { .. } | Submission::Empty)
}

/// Seconds in an interval written like `10m`, `2h`, `30s` or `5 min`.
fn parse_every(text: &str) -> Option<u64> {
    let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    let amount: u64 = text[..digits].parse().ok()?;
    let unit = match &text[digits..] {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        _ => return None,
    };
    (amount > 0).then_some(amount * unit)
}

/// Reads a submitted line. `agents` are the tab names and `models` the
/// model names the router accepts after `@`.
pub fn parse_submission(input: &str, agents: &[String], models: &[String]) -> Submission {
    let input = input.trim();
    if input.is_empty() {
        return Submission::Empty;
    }
    let (head, rest) = match input.split_once(char::is_whitespace) {
        Some((head, rest)) => (head, rest.trim()),
        None => (input, ""),
    };

    if let Some(name) = head.strip_prefix('@') {
        let name = name.to_lowercase();
        if agents.contains(&name) {
            return if rest.is_empty() {
                Submission::SwitchTab(name)
            } else {
                Submission::Task { target: Some(Target::Agent(name)), text: rest.to_string() }
            };
        }
        if models.contains(&name) {
            return if rest.is_empty() {
                Submission::NotYet("put the task after the model name, for example @fable plan the cache layer")
            } else {
                Submission::Task { target: Some(Target::Model(name)), text: rest.to_string() }
            };
        }
    }

    if let Some(command) = head.strip_prefix('/') {
        match command {
            "quit" | "q" | "exit" => return Submission::Quit,
            "restart" => return Submission::Restart,
            "help" | "?" => return Submission::Help,
            "tab" if rest.is_empty() => return Submission::NextTab,
            "tab" => return Submission::SwitchTab(rest.to_lowercase()),
            "pin" if rest.is_empty() => return Submission::PinHere,
            "pin" => return Submission::Pin(rest.to_lowercase()),
            "unpin" => return Submission::Unpin,
            "mouse" => {
                return Submission::Mouse(match rest {
                    "on" => Some(true),
                    "off" => Some(false),
                    _ => None,
                });
            }
            "loops" => return Submission::Loops,
            "loop" => {
                if let Some(id) = rest.strip_prefix("stop ") {
                    return Submission::LoopStop(id.trim().to_uppercase());
                }
                let parsed =
                    rest.strip_prefix("every ").and_then(|rest| rest.split_once(':')).and_then(|(span, task)| {
                        let task = task.trim();
                        let every_secs = parse_every(span)?;
                        (!task.is_empty()).then(|| Submission::Loop { every_secs, task: task.to_string() })
                    });
                return parsed
                    .unwrap_or(Submission::NotYet("use /loop every 10m: <task> · /loops lists them · /loop stop L1"));
            }
            "usage" => return Submission::Usage,
            _ => {}
        }
    }

    Submission::Task { target: None, text: input.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(s: &str) -> PromptLine {
        let mut p = PromptLine::default();
        for c in s.chars() {
            p.insert_char(c);
        }
        p
    }
    fn agents() -> Vec<String> {
        vec!["claude".into(), "codex".into(), "agy".into()]
    }
    fn models() -> Vec<String> {
        vec!["fable".into(), "sonnet".into(), "neon".into()]
    }
    fn task(agent: Option<&str>, text: &str) -> Submission {
        Submission::Task { target: agent.map(|name| Target::Agent(name.to_string())), text: text.to_string() }
    }

    #[test]
    fn typing_appends_at_the_cursor() {
        let mut p = typed("helo");
        p.left();
        p.insert_char('l');
        assert_eq!(p.text(), "hello");
    }

    #[test]
    fn backspace_removes_a_whole_multibyte_character() {
        let mut p = typed("a한");
        p.backspace();
        assert_eq!(p.text(), "a");
        p.backspace();
        p.backspace();
        assert_eq!(p.text(), "");
    }

    #[test]
    fn delete_removes_the_character_under_the_cursor() {
        let mut p = typed("abc");
        p.home();
        p.delete();
        assert_eq!(p.text(), "bc");
        p.end();
        p.delete();
        assert_eq!(p.text(), "bc");
    }

    #[test]
    fn cursor_stops_at_both_ends() {
        let mut p = typed("ab");
        p.right();
        p.insert_char('c');
        p.home();
        p.left();
        p.insert_char('>');
        assert_eq!(p.text(), ">abc");
    }

    #[test]
    fn delete_word_back_removes_the_word_and_the_spaces_after_it() {
        let mut p = typed("fix the  tests  ");
        p.delete_word_back();
        assert_eq!(p.text(), "fix the  ");
        p.delete_word_back();
        assert_eq!(p.text(), "fix ");
    }

    #[test]
    fn kill_to_start_and_end() {
        let mut p = typed("abcdef");
        p.left();
        p.left();
        p.kill_to_end();
        assert_eq!(p.text(), "abcd");
        p.left();
        p.kill_to_start();
        assert_eq!(p.text(), "d");
    }

    #[test]
    fn take_returns_text_and_empties_the_line() {
        let mut p = typed("go");
        assert_eq!(p.take(), "go");
        assert!(p.is_empty());
        p.insert_char('x');
        assert_eq!(p.text(), "x");
    }

    #[test]
    fn set_replaces_text_and_moves_cursor_to_the_end() {
        let mut p = typed("old");
        p.set("new text");
        p.insert_char('!');
        assert_eq!(p.text(), "new text!");
    }

    fn row_texts(p: &PromptLine, width: usize) -> Vec<String> {
        p.rows(width).into_iter().map(|row| p.shown(row)).collect()
    }

    #[test]
    fn a_short_message_is_one_row_with_the_cursor_after_it() {
        let p = typed("한글a");
        let rows = p.rows(20);
        assert_eq!(row_texts(&p, 20), ["한글a"]);
        assert_eq!(p.cursor_in(&rows), (0, 5), "wide characters take two columns");
    }

    #[test]
    fn a_long_message_wraps_between_words() {
        let p = typed("fix the flaky test in the parser");
        assert_eq!(row_texts(&p, 12), ["fix the ", "flaky test ", "in the ", "parser"]);
        assert_eq!(p.cursor_in(&p.rows(12)), (3, 6));
    }

    #[test]
    fn a_word_longer_than_the_bar_is_cut() {
        let p = typed("0123456789abc");
        assert_eq!(row_texts(&p, 5), ["01234", "56789", "abc"]);
    }

    #[test]
    fn a_new_line_starts_a_new_row() {
        let mut p = PromptLine::default();
        p.insert_str("first\nsecond\n\nlast");
        assert_eq!(row_texts(&p, 20), ["first", "second", "", "last"]);
        assert_eq!(p.cursor_in(&p.rows(20)), (3, 4));
    }

    #[test]
    fn pasted_line_endings_of_any_kind_become_new_lines() {
        let mut p = PromptLine::default();
        p.insert_str("a\r\nb\rc");
        assert_eq!(p.text(), "a\nb\nc");
    }

    #[test]
    fn a_tab_is_shown_as_spaces_and_kept_in_the_text() {
        let mut p = PromptLine::default();
        p.insert_str("a\tb");
        assert_eq!(row_texts(&p, 20), ["a    b"]);
        assert_eq!(p.cursor_in(&p.rows(20)), (0, 6));
        assert_eq!(p.text(), "a\tb");
    }

    #[test]
    fn up_and_down_move_between_rows_and_say_when_there_is_none() {
        let mut p = PromptLine::default();
        p.insert_str("abcdef\nxy\n12345");
        assert!(p.up(20));
        assert_eq!(p.cursor_in(&p.rows(20)), (1, 2), "a shorter row puts the cursor at its end");
        assert!(p.up(20));
        assert_eq!(p.cursor_in(&p.rows(20)), (0, 5), "and the next row that is long enough gets the column back");
        assert!(!p.up(20), "already on the first row");
        assert!(p.down(20));
        assert!(p.down(20));
        assert!(!p.down(20), "already on the last row");
        p.insert_char('!');
        assert_eq!(p.text(), "abcdef\nxy\n12345!");
    }

    #[test]
    fn a_run_of_up_and_down_keeps_to_its_column_across_short_rows() {
        let mut p = PromptLine::default();
        p.insert_str("a long first line\n\nthe third line here");
        assert!(p.up(40));
        assert!(p.up(40));
        assert_eq!(p.cursor_in(&p.rows(40)), (0, 17), "the empty row in between did not pull the cursor left");
        assert!(p.down(40));
        assert!(p.down(40));
        assert_eq!(p.cursor_in(&p.rows(40)), (2, 19));
        p.left();
        p.up(40);
        p.up(40);
        assert_eq!(p.cursor_in(&p.rows(40)), (0, 17), "a new run starts from where the cursor is");
    }

    #[test]
    fn up_and_down_work_inside_a_wrapped_line() {
        let mut p = typed("0123456789abc");
        assert!(p.up(5));
        assert_eq!(p.cursor_in(&p.rows(5)), (1, 3));
        assert!(p.up(5));
        assert_eq!(p.cursor_in(&p.rows(5)), (0, 3));
        p.insert_char('X');
        assert_eq!(p.text(), "012X3456789abc");
    }

    #[test]
    fn home_and_end_stay_on_the_line_the_cursor_is_on() {
        let mut p = PromptLine::default();
        p.insert_str("one\ntwo");
        p.home();
        p.insert_char('>');
        p.end();
        p.insert_char('<');
        assert_eq!(p.text(), "one\n>two<");
        p.up(20);
        p.home();
        p.insert_char('[');
        assert_eq!(p.text(), "[one\n>two<");
    }

    #[test]
    fn killing_a_line_leaves_the_other_lines() {
        let mut p = PromptLine::default();
        p.insert_str("one\ntwo");
        p.kill_to_start();
        assert_eq!(p.text(), "one\n");
        p.kill_to_start();
        assert_eq!(p.text(), "one", "at the start of a line it joins the line before");
        p.home();
        p.kill_to_end();
        assert_eq!(p.text(), "");
    }

    #[test]
    fn a_name_being_typed_is_one_word_that_begins_with_a_slash_or_an_at() {
        assert_eq!(typed("/us").naming(), Some("/us"));
        assert_eq!(typed("@co").naming(), Some("@co"));
        assert_eq!(typed("/pin codex").naming(), None);
        assert_eq!(typed("fix it").naming(), None);
        let mut p = typed("/us");
        p.left();
        assert_eq!(p.naming(), None, "only with the cursor at the end");
    }

    #[test]
    fn blank_line_is_empty() {
        assert_eq!(parse_submission("   ", &agents(), &models()), Submission::Empty);
    }

    #[test]
    fn plain_text_is_a_task_for_whichever_agent_is_chosen() {
        assert_eq!(parse_submission(" add rate limiting ", &agents(), &models()), task(None, "add rate limiting"));
    }

    #[test]
    fn at_agent_prefix_targets_that_agent() {
        assert_eq!(
            parse_submission("@codex fix the tests", &agents(), &models()),
            task(Some("codex"), "fix the tests")
        );
        assert_eq!(parse_submission("@Codex fix", &agents(), &models()), task(Some("codex"), "fix"));
    }

    #[test]
    fn at_agent_alone_switches_tab() {
        assert_eq!(parse_submission("@agy", &agents(), &models()), Submission::SwitchTab("agy".into()));
    }

    #[test]
    fn at_something_else_is_ordinary_task_text() {
        assert_eq!(
            parse_submission("@src/main.rs explain this", &agents(), &models()),
            task(None, "@src/main.rs explain this")
        );
    }

    #[test]
    fn at_model_prefix_asks_for_that_model() {
        assert_eq!(
            parse_submission("@fable plan the SSO work", &agents(), &models()),
            Submission::Task { target: Some(Target::Model("fable".into())), text: "plan the SSO work".into() }
        );
        assert_eq!(
            parse_submission("@Neon review this", &agents(), &models()),
            Submission::Task { target: Some(Target::Model("neon".into())), text: "review this".into() }
        );
    }

    #[test]
    fn a_model_name_alone_asks_for_the_task() {
        assert!(matches!(parse_submission("@fable", &agents(), &models()), Submission::NotYet(_)));
    }

    #[test]
    fn an_agent_name_wins_over_a_model_of_the_same_name() {
        let models = vec!["codex".to_string()];
        assert_eq!(parse_submission("@codex go", &agents(), &models), task(Some("codex"), "go"));
    }

    #[test]
    fn alb_commands() {
        assert_eq!(parse_submission("/quit", &agents(), &models()), Submission::Quit);
        assert_eq!(parse_submission("/q", &agents(), &models()), Submission::Quit);
        assert_eq!(parse_submission("/restart", &agents(), &models()), Submission::Restart);
        assert_eq!(parse_submission("/help", &agents(), &models()), Submission::Help);
        assert_eq!(parse_submission("/tab codex", &agents(), &models()), Submission::SwitchTab("codex".into()));
        assert_eq!(parse_submission("/tab 2", &agents(), &models()), Submission::SwitchTab("2".into()));
        assert_eq!(parse_submission("/mouse", &agents(), &models()), Submission::Mouse(None));
        assert_eq!(parse_submission("/mouse off", &agents(), &models()), Submission::Mouse(Some(false)));
        assert_eq!(parse_submission("/mouse on", &agents(), &models()), Submission::Mouse(Some(true)));
    }

    #[test]
    fn later_stage_commands_are_not_passed_to_an_agent() {
        // claude has its own /loop, so this must never be forwarded by accident
        assert_eq!(parse_submission("/usage", &agents(), &models()), Submission::Usage);
    }

    #[test]
    fn loop_commands() {
        let parse = |text: &str| parse_submission(text, &agents(), &models());
        assert_eq!(
            parse("/loop every 10m: run tests, fix failures"),
            Submission::Loop { every_secs: 600, task: "run tests, fix failures".into() }
        );
        assert_eq!(
            parse("/loop every 2h: check the build"),
            Submission::Loop { every_secs: 7200, task: "check the build".into() }
        );
        assert_eq!(parse("/loop every 30s: ping"), Submission::Loop { every_secs: 30, task: "ping".into() });
        assert_eq!(parse("/loop stop L2"), Submission::LoopStop("L2".into()));
        assert_eq!(parse("/loops"), Submission::Loops);
        // anything else gets the usage line, and is never passed to an agent
        for bad in ["/loop", "/loop run tests", "/loop every soon: x", "/loop every 10m:", "/loop every 10m run tests"]
        {
            assert!(matches!(parse(bad), Submission::NotYet(_)), "{bad}");
        }
    }

    #[test]
    fn pin_and_unpin() {
        assert_eq!(parse_submission("/pin Codex", &agents(), &models()), Submission::Pin("codex".into()));
        assert_eq!(parse_submission("/unpin", &agents(), &models()), Submission::Unpin);
        assert_eq!(parse_submission("/pin", &agents(), &models()), Submission::PinHere);
    }

    #[test]
    fn tab_on_its_own_shows_the_next_tab() {
        assert_eq!(parse_submission("/tab", &agents(), &models()), Submission::NextTab);
    }

    #[test]
    fn a_line_for_the_shell_of_a_cli_is_its_own_too() {
        assert!(is_cli_command("!ls -la"));
        assert!(is_cli_command("! git status"));
        assert!(is_shell_line("!ls -la") && is_shell_line("  ! git status"));
        assert!(!is_cli_command("!") && !is_shell_line("! "));
        assert!(!is_shell_line("/compact") && !is_shell_line("wow! that worked"));
    }

    #[test]
    fn a_file_path_is_not_a_command() {
        assert!(is_cli_command("/compact"));
        assert!(is_cli_command("/model sonnet"));
        assert!(is_cli_command("/tools:exec list flags"));
        assert!(!is_cli_command("/Users/me/Desktop/shot.png what is wrong here"));
        assert!(!is_cli_command("/tmp/x"));
        assert!(!is_cli_command("/"));
        assert!(!is_cli_command("fix /tmp/x"));
    }

    #[test]
    fn alb_knows_its_own_commands_from_a_clis() {
        let own = |text: &str| is_own_command(text, &agents(), &models());
        for line in ["/usage", "/tab", "/tab codex", "/pin", "/unpin", "/loops", "/loop", "/help", "/quit", "/mouse"] {
            assert!(own(line), "{line}");
        }
        for line in ["/compact", "/model sonnet", "/usag", "usage", "@codex /usage", ""] {
            assert!(!own(line), "{line}");
        }
        // every command in the list shown to the user is one alb runs itself
        for (name, _) in COMMANDS {
            assert!(own(name), "{name}");
        }
    }

    #[test]
    fn other_slash_commands_go_to_the_agent() {
        assert_eq!(parse_submission("/compact", &agents(), &models()), task(None, "/compact"));
        assert_eq!(parse_submission("/model sonnet", &agents(), &models()), task(None, "/model sonnet"));
    }
}
