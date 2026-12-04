//! The ALB prompt bar: a one-line editor, and the rules for what a
//! submitted line means.

use unicode_width::UnicodeWidthChar;

/// Text typed into the ALB prompt bar, with a cursor.
#[derive(Clone, Debug, Default)]
pub struct PromptLine {
    text: String,
    /// Byte offset of the cursor inside `text`, always on a char boundary.
    cursor: usize,
}

impl PromptLine {
    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn insert_char(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }
    pub fn insert_str(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }
    pub fn backspace(&mut self) {
        if let Some(prev) = self.prev_boundary() {
            self.text.replace_range(prev..self.cursor, "");
            self.cursor = prev;
        }
    }
    pub fn delete(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.text.replace_range(self.cursor..next, "");
        }
    }
    pub fn left(&mut self) {
        if let Some(prev) = self.prev_boundary() {
            self.cursor = prev;
        }
    }
    pub fn right(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.cursor = next;
        }
    }
    pub fn home(&mut self) {
        self.cursor = 0;
    }
    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }
    pub fn delete_word_back(&mut self) {
        let before = &self.text[..self.cursor];
        let word_end = before.trim_end().len();
        let start = before[..word_end]
            .rfind(char::is_whitespace)
            .map_or(0, |i| i + before[i..].chars().next().map_or(1, char::len_utf8));
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }
    pub fn kill_to_start(&mut self) {
        self.text.replace_range(..self.cursor, "");
        self.cursor = 0;
    }
    pub fn kill_to_end(&mut self) {
        self.text.truncate(self.cursor);
    }
    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
    /// Replaces the whole line and puts the cursor at the end.
    pub fn set(&mut self, s: &str) {
        self.text = s.to_string();
        self.cursor = self.text.len();
    }
    /// Returns the text and leaves the line empty.
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }
    /// The part of the line that fits in `width` columns with the cursor in
    /// view, and the cursor's column inside that part. Line breaks from a
    /// paste are shown as `↵`.
    pub fn view(&self, width: usize) -> (String, usize) {
        let shown = |c: char| if c == '\n' || c == '\r' { '↵' } else { c };
        let cols = |c: char| shown(c).width().unwrap_or(0);

        // Drop characters from the left until the text before the cursor,
        // plus one column for the cursor itself, fits.
        let before = &self.text[..self.cursor];
        let mut start = 0;
        let mut before_cols: usize = before.chars().map(cols).sum();
        for (i, c) in before.char_indices() {
            if before_cols < width {
                break;
            }
            before_cols -= cols(c);
            start = i + c.len_utf8();
        }

        let mut out = String::new();
        let mut used = 0;
        for c in self.text[start..].chars() {
            let w = cols(c);
            if used + w > width {
                break;
            }
            out.push(shown(c));
            used += w;
        }
        (out, before_cols)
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
    Quit,
    Restart,
    Help,
    /// `/mouse`, `/mouse on`, `/mouse off`.
    Mouse(Option<bool>),
    /// `/pin <agent>`: send every task there until `/unpin`.
    Pin(String),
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
            "tab" | "pin" if rest.is_empty() => return Submission::Help,
            "tab" => return Submission::SwitchTab(rest.to_lowercase()),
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

    #[test]
    fn view_counts_wide_characters_as_two_columns() {
        let p = typed("한글a");
        assert_eq!(p.view(20), ("한글a".to_string(), 5));
    }

    #[test]
    fn view_scrolls_to_keep_the_cursor_visible() {
        let p = typed("0123456789");
        let (shown, col) = p.view(5);
        assert_eq!(shown, "6789");
        assert_eq!(col, 4);
    }

    #[test]
    fn view_shows_pasted_line_breaks_as_a_symbol() {
        let mut p = PromptLine::default();
        p.insert_str("a\nb");
        assert_eq!(p.view(20), ("a↵b".to_string(), 3));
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
        assert_eq!(parse_submission("/pin", &agents(), &models()), Submission::Help);
    }

    #[test]
    fn other_slash_commands_go_to_the_agent() {
        assert_eq!(parse_submission("/compact", &agents(), &models()), task(None, "/compact"));
        assert_eq!(parse_submission("/model sonnet", &agents(), &models()), task(None, "/model sonnet"));
    }
}
