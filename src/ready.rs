//! Tells an agent's input box from the questions it can open on.
//!
//! Each CLI can start on "trust this folder?", "update now?" or a notice,
//! with a default answer that Enter would confirm. alb types a task only
//! when the place to type is actually on screen.
//!
//! The patterns come from screens seen on 2026-12-02 (claude 2.1.334,
//! codex 0.173.0, agy 1.5.22) and 2026-12-04 (claude 2.1.336). When a CLI
//! changes its look, the worst case is "not ready": alb then leaves the
//! task in the prompt bar and says so.

use crate::config::AgentKind;

/// True when the agent's own input box is showing.
pub fn input_ready(kind: AgentKind, screen: &vt100::Screen) -> bool {
    let rows: Vec<String> = screen.rows(0, screen.size().1.get()).collect();
    match kind {
        // Claude Code can show a question or a menu above its input box
        // and give the keys to that; Enter would then pick a choice. Its
        // list of sessions has a box as well, one that starts a new session.
        AgentKind::Claude => {
            boxed_prompt(&rows, '❯').is_some_and(|at| !has_choices(&rows[..at], '❯') && !lists_sessions(&rows[at..]))
        }
        AgentKind::Agy => boxed_prompt(&rows, '>').is_some(),
        AgentKind::Codex => codex_composer(&rows),
        // No pattern known. The caller waits for a quiet screen instead.
        AgentKind::Gemini | AgentKind::Other => true,
    }
}

/// How much of a message's first line is looked for after the prompt mark,
/// and how long a row of the box must be to count as a piece of the message.
const MESSAGE_START: usize = 12;
/// How far below the prompt mark a message is looked for.
const BOX_REACH: usize = 24;

/// True when the agent's input box holds the message alb typed into it.
/// alb asks this before it presses Enter. A box with a message in it is
/// still the box whatever the message looks like, and a question that
/// opened in its place does not hold the message. The message is there
/// when its first words stand after the prompt mark, when the CLI shows
/// its short note for a long paste, or when a row of the box is a piece of
/// the message: a box too small for it shows only a part, scrolled.
pub fn shows_message(kind: AgentKind, screen: &vt100::Screen, message: &str) -> bool {
    message_in_box(kind, screen, message, false)
}

/// Asked after Enter was pressed: is the message still in the box? Then the
/// key was not taken and may be pressed again. This is asked more strictly
/// than before the first Enter. A message that was taken stands in the
/// conversation with the same mark, so only a box that is drawn as one
/// counts: a rule right above it.
pub fn still_shows_message(kind: AgentKind, screen: &vt100::Screen, message: &str) -> bool {
    message_in_box(kind, screen, message, true)
}

fn message_in_box(kind: AgentKind, screen: &vt100::Screen, message: &str, drawn_as_box: bool) -> bool {
    let rows: Vec<String> = screen.rows(0, screen.size().1.get()).collect();
    let (mark, boxed) = match kind {
        AgentKind::Claude => ('❯', true),
        AgentKind::Agy => ('>', true),
        AgentKind::Codex => ('›', false),
        AgentKind::Gemini | AgentKind::Other => return false,
    };
    let squeezed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    // A message that begins with "!" turns the box to shell mode. Each of
    // the three then draws the "!" where its prompt mark was, under a rule,
    // and the command after it.
    if let Some(command) = message.trim_start().strip_prefix('!') {
        let command = squeezed(command);
        let begins: String = command.chars().take(MESSAGE_START).collect();
        // The box is closed by a rule, with nothing but more of the command
        // before it. A line that was run has its output there instead.
        let closed = |at: usize| {
            let below = &rows[at + 1..];
            let end = below.iter().take(BOX_REACH).position(|row| is_rule(row));
            end.is_some_and(|end| below[..end].iter().all(|row| command.contains(&squeezed(row))))
        };
        let in_shell_box = |(at, row): (usize, &String)| {
            at > 0
                && is_rule(&rows[at - 1])
                && row.strip_prefix('!').is_some_and(|typed| squeezed(typed).starts_with(&begins))
                && closed(at)
        };
        if rows.iter().enumerate().any(in_shell_box) {
            return true;
        }
        if drawn_as_box {
            return false;
        }
    }
    // Earlier messages stand higher up with the same mark: the box is the
    // lowest place where the mark is at the left edge.
    let Some(at) = rows.iter().rposition(|row| row.starts_with(mark)) else { return false };
    if (boxed || drawn_as_box) && !(at > 0 && is_rule(&rows[at - 1])) {
        return false;
    }
    let whole = squeezed(message);
    let typed = squeezed(&rows[at][mark.len_utf8()..]);
    let begins: String = whole.chars().take(MESSAGE_START).collect();
    if typed.starts_with("[Pasted") || (!begins.is_empty() && typed.starts_with(&begins)) {
        return true;
    }
    rows[at + 1..].iter().take(BOX_REACH).take_while(|row| !is_rule(row)).any(|row| {
        let piece = squeezed(row);
        piece.chars().count() >= MESSAGE_START && whole.contains(&piece)
    })
}

/// The family of models agy says it is running. The line under its input
/// box ends in `auto · Gemini 4 Neon · high`. `None` for the other CLIs,
/// whose models share one allowance, and when that line is not on screen.
pub fn model_family(kind: AgentKind, screen: &vt100::Screen) -> Option<String> {
    if kind != AgentKind::Agy {
        return None;
    }
    let rows: Vec<String> = screen.rows(0, screen.size().1.get()).collect();
    let last = rows.iter().rev().find(|row| !row.trim().is_empty())?;
    // From the right: the effort, the model, and the mode in front of them.
    let mut fields = last.rsplit(" · ");
    let (_effort, model, _mode) = (fields.next()?, fields.next()?, fields.next()?);
    let family = model.split_whitespace().next()?.to_lowercase();
    family.chars().all(char::is_alphabetic).then_some(family)
}

/// A horizontal line across the screen, possibly with a short label in it.
fn is_rule(row: &str) -> bool {
    let row = row.trim();
    let total = row.chars().count();
    total >= 20 && row.chars().filter(|c| *c == '─').count() * 10 >= total * 8
}

/// Claude Code and agy draw their input box as a prompt mark at the left
/// edge with a rule right above it and another below the text. Their
/// questions use the same mark as a selection cursor, but indented or with
/// text above, never inside such a box. Returns the row the mark is on.
fn boxed_prompt(rows: &[String], mark: char) -> Option<usize> {
    rows.iter().enumerate().position(|(i, row)| {
        row.starts_with(mark)
            && i > 0
            && is_rule(&rows[i - 1])
            && rows[i + 1..].iter().take(8).any(|below| is_rule(below))
    })
}

/// True when Claude Code's input box is the one under its list of
/// sessions, which the left arrow opens. The box says so while it is
/// empty, and the key reminders under it are the list's: every one seen
/// offers ctrl+x. `from_box` starts at the row with the prompt mark. Text
/// typed into the box is not looked at, only what follows the rule that
/// closes it, so a message that quotes these words changes nothing.
fn lists_sessions(from_box: &[String]) -> bool {
    let Some((first, below)) = from_box.split_first() else { return false };
    if first.trim_end() == "❯ describe a task for a new session" {
        return true;
    }
    let Some(closing) = below.iter().take(8).position(|row| is_rule(row)) else { return false };
    below[closing + 1..].iter().take(3).any(|row| row.contains("ctrl+x to "))
}

/// How far above the input box a list of choices is looked for.
const CHOICES_REACH: usize = 14;

/// True when the last rows of `above` hold a list of choices: the mark,
/// indented, in front of one line, and a neighbouring line starting right
/// under that line's text. A shell prompt quoted in a reply also has an
/// indented mark, but nothing lined up with it.
fn has_choices(above: &[String], mark: char) -> bool {
    let indent = |row: &str| row.chars().take_while(|c| *c == ' ').count();
    let from = above.len().saturating_sub(CHOICES_REACH);
    let rows = &above[from..];
    rows.iter().enumerate().any(|(i, row)| {
        let marked = indent(row);
        let is_cursor = marked > 0 && row[marked..].starts_with(mark) && row[marked..].chars().nth(1) == Some(' ');
        let lined_up =
            |other: Option<&String>| other.is_some_and(|other| !other.trim().is_empty() && indent(other) == marked + 2);
        is_cursor && (lined_up(rows.get(i + 1)) || lined_up(i.checked_sub(1).and_then(|before| rows.get(before))))
    })
}

/// Codex marks its composer with `›`. Its questions use the same mark in
/// front of an option, which is numbered in some versions and not in
/// others. Three things give a question away: a number after the mark or
/// on the next line, a last line that says what Enter does, and the option
/// of its "Update available" question, where Enter upgrades codex for the
/// whole machine.
fn codex_composer(rows: &[String]) -> bool {
    let numbered = |text: &str| {
        let text = text.trim_start();
        let digits = text.chars().take_while(char::is_ascii_digit).count();
        digits > 0 && text[digits..].starts_with(". ")
    };
    let says_what_enter_does = |row: &String| {
        let row = row.trim().to_lowercase();
        row.starts_with("press enter to continue") || row.starts_with("enter continue")
    };
    let blank = |row: &String| row.trim().is_empty();
    rows.iter().enumerate().any(|(i, row)| {
        // The rows that stand together with this one, with no empty row
        // between them: a list of options is such a block.
        let first = (0..i).rev().find(|above| blank(&rows[*above])).map_or(0, |above| above + 1);
        let last = (i..rows.len()).find(|below| blank(&rows[*below])).unwrap_or(rows.len());
        row.strip_prefix("› ").is_some_and(|typed| !numbered(typed))
            && !rows[i + 1..].iter().find(|below| !blank(below)).is_some_and(|below| numbered(below))
            && !rows[i + 1..].iter().any(says_what_enter_does)
            && !rows[first..last].iter().any(|option| option.contains("Update now (runs"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{Emulator, HostColors};

    fn screen_of(lines: &[&str]) -> Emulator {
        let mut emu = Emulator::new(30, 110, 0, HostColors::default());
        emu.feed(lines.join("\r\n").as_bytes());
        emu
    }
    fn ready(kind: AgentKind, lines: &[&str]) -> bool {
        input_ready(kind, screen_of(lines).screen())
    }
    const RULE: &str = "──────────────────────────────────────────────────────────────────────";

    #[test]
    fn claude_input_box_is_ready() {
        let lines = [
            "⏺ pong",
            "",
            "✻ Crunched for 2s",
            RULE,
            "❯ Try \"fix typecheck errors\"",
            RULE,
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
        ];
        assert!(ready(AgentKind::Claude, &lines));
    }

    #[test]
    fn claude_input_box_with_several_typed_lines_is_ready() {
        let lines = [RULE, "❯ first line", "  second line", "  third line", RULE, "  ? for shortcuts"];
        assert!(ready(AgentKind::Claude, &lines));
    }

    #[test]
    fn claude_trust_question_is_not_ready() {
        let lines = [
            RULE,
            " Accessing workspace:",
            "",
            " /Users/someone/project",
            "",
            " Quick safety check: Is this a project you created or one you trust?",
            "",
            " ❯ No, exit",
            "   Yes, I trust this folder",
            "",
            " Enter to confirm · Esc to cancel",
        ];
        assert!(!ready(AgentKind::Claude, &lines));
    }

    #[test]
    fn claude_settings_notice_is_not_ready() {
        let lines = [
            RULE,
            "  Autocompact now defaults to 400k tokens",
            "  Auto will now compact near 400k tokens instead of 1M.",
            "  ❯ Apply (all models)",
            "    Apply (Haiku 5.5 only)",
            "    Keep 1M",
            "  Enter to confirm · Esc to close",
        ];
        assert!(!ready(AgentKind::Claude, &lines));
    }

    #[test]
    fn claude_question_shown_above_its_input_box_is_not_ready() {
        // seen 2026-12-02 on claude 2.1.335: the box stays on screen, but
        // the keys go to the question and Enter would answer "Yes"
        let lines = [
            "❯ what is 2+2?",
            RULE,
            "  Teach auto mode about your environment?",
            "  Auto mode works better when it knows your environment. Takes about a minute.",
            "  ❯ 1. Yes",
            "    2. Not now",
            "    3. Don't show again",
            "  Enter to confirm · Esc to cancel",
            RULE,
            "❯ ",
            RULE,
            "  usage · week 27%",
            "  ⏵⏵ auto mode on (shift+tab to cycle)",
        ];
        assert!(!ready(AgentKind::Claude, &lines));

        // the same with the last choice marked
        let lines = [
            RULE,
            "  Teach auto mode about your environment?",
            "    1. Yes",
            "    2. Not now",
            "  ❯ 3. Don't show again",
            "  Enter to confirm · Esc to cancel",
            RULE,
            "❯ ",
            RULE,
        ];
        assert!(!ready(AgentKind::Claude, &lines));
    }

    #[test]
    fn claude_command_menu_above_its_input_box_is_not_ready() {
        // the user is picking a command; a task typed now would land in it
        let lines = [
            "  ❯ /exit                                       Exit the CLI",
            "    /context                                    Show what fills the context",
            RULE,
            "❯ /exit",
            RULE,
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
        ];
        assert!(!ready(AgentKind::Claude, &lines));
    }

    #[test]
    fn claude_list_of_sessions_is_not_ready_though_it_has_an_input_box() {
        // seen 2026-12-04 on claude 2.1.336 after the left arrow: the box
        // under the list starts a new session, so a task typed into it
        // would leave the conversation it was meant for
        let list = |cursor_on_first: bool, footer: &'static str| {
            let (first, second) = if cursor_on_first { ("❯", " ") } else { (" ", "❯") };
            vec![
                " ▐▛███▛█   Claude Code v2.1.336".to_string(),
                "▝▜██████▀  New sessions: Fable 5.2 · xhigh effort · ~/project".to_string(),
                " ▝▝   ▝▝   2 awaiting input · 1 completed".to_string(),
                String::new(),
                "  Your session moved to the background · enter opens it · esc returns to it".to_string(),
                String::new(),
                "  Needs input".to_string(),
                format!("{first} ✻ current session                  project                        2s"),
                format!("{second} ✻ new session                      send a prompt to start         3m"),
                String::new(),
                "  Completed".to_string(),
                "  ∙ Add a rate limiter              The tests pass now             1h".to_string(),
                String::new(),
                RULE.to_string(),
                "❯ describe a task for a new session".to_string(),
                RULE.to_string(),
                footer.to_string(),
            ]
        };
        for (cursor_on_first, footer) in [
            (true, "  ⏵⏵ bypass permissions · enter to return · space to reply · ctrl+x to remove · ? for shortcuts"),
            (false, "  ⏵⏵ bypass permissions · enter to open · space to reply · ctrl+x to remove · ? for shortcuts"),
            (false, "  ⏵⏵ bypass permissions · enter to collapse · ctrl+x to remove all · ? for shortcuts"),
            // after ctrl+x on a session, while it waits for the second press
            (false, "  ctrl+x to confirm"),
            // reminders alb has not seen yet: the box still says what it is for
            (true, "  ⏵⏵ bypass permissions · enter to rename"),
        ] {
            let lines = list(cursor_on_first, footer);
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            assert!(!ready(AgentKind::Claude, &lines), "{footer}");
        }
    }

    #[test]
    fn claude_is_ready_when_its_reply_only_talks_about_removing_things() {
        // the words that give the list of sessions away count only in the
        // line of key reminders under the box, never in the conversation
        let lines = [
            "⏺ Press ctrl+x to remove the entry, then enter to return.",
            "",
            RULE,
            "❯ ",
            RULE,
            "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents",
        ];
        assert!(ready(AgentKind::Claude, &lines));
        let typed = [RULE, "❯ how does ctrl+x to remove work in tmux?", RULE, "  ? for shortcuts"];
        assert!(ready(AgentKind::Claude, &typed));
        let typed = [RULE, "❯ describe a task for a new session, in French", RULE, "  ? for shortcuts"];
        assert!(ready(AgentKind::Claude, &typed));
    }

    #[test]
    fn claude_is_ready_under_earlier_messages_and_under_a_shell_prompt_in_its_output() {
        let lines = ["❯ what is 2+2?", "", "⏺ 4", "", "✻ Cogitated for 2s", RULE, "❯ ", RULE];
        assert!(ready(AgentKind::Claude, &lines));
        // a ❯ in quoted terminal output is not a list of choices
        let lines = ["⏺ I ran it:", "  ❯ npm test", "  PASS src/app.test.ts", "", RULE, "❯ ", RULE];
        assert!(ready(AgentKind::Claude, &lines));
    }

    #[test]
    fn codex_input_box_is_ready() {
        let lines = [
            "  >_ OpenAI Codex (v0.173.0)",
            "     ~",
            "",
            "› Ask Codex to do anything",
            "",
            "  GPT-5.6-Sol max · ~",
            "  ← for agents · ? for shortcuts",
        ];
        assert!(ready(AgentKind::Codex, &lines));
        let typed = ["• pong", "", "› Reply with only the word pong.", "", "  GPT-5.6-Sol max · ~"];
        assert!(ready(AgentKind::Codex, &typed));
    }

    #[test]
    fn codex_update_question_is_not_ready() {
        // Enter here would run a system-wide upgrade
        let lines = [
            "  Update available · 0.172.0 → 0.173.0",
            "  Release notes: https://github.com/openai/codex/releases/latest",
            "",
            "› 1. Update now (runs `brew upgrade --cask codex`)",
            "  2. Skip",
            "  3. Skip until next version",
            "",
            "  enter continue · esc skip",
        ];
        assert!(!ready(AgentKind::Codex, &lines));
    }

    #[test]
    fn codex_update_question_is_not_ready_whatever_its_options_look_like() {
        // 2026-12-04, codex 0.173.0 with 0.174.0 out: alb typed a message
        // into this question and its Enter chose "Update now", which
        // upgraded codex through Homebrew. The screen was not kept. It
        // passed for an input box, so its options were not numbered as they
        // had been two days before. The wording is the one found in codex's
        // own program file.
        let lines = [
            "  ✨ Update available! 0.173.0 -> 0.174.0",
            "",
            "  See full release notes: https://github.com/openai/codex/releases/latest",
            "",
            "› Update now (runs `brew upgrade --cask codex`)",
            "  Skip",
            "  Skip until next version",
            "",
            "  Press enter to continue",
        ];
        assert!(!ready(AgentKind::Codex, &lines));
        // with the cursor on another option
        let lines = [
            "  ✨ Update available! 0.173.0 -> 0.174.0",
            "",
            "  Update now (runs `brew upgrade --cask codex`)",
            "› Skip",
            "  Skip until next version",
        ];
        assert!(!ready(AgentKind::Codex, &lines));
    }

    #[test]
    fn a_codex_screen_that_says_enter_continues_is_a_question() {
        // whatever it asks and however its options are drawn
        for footer in ["  Press enter to continue", "  enter continue · esc back", "  Press Enter to continue."] {
            let lines = ["  Something new", "", "› Yes, go ahead", "  No, not now", "", footer];
            assert!(!ready(AgentKind::Codex, &lines), "{footer}");
        }
        // the same words in a reply above the input box change nothing
        let reply = [
            "• The installer prints this and waits:",
            "  Press enter to continue",
            "",
            "› Ask Codex to do anything",
            "",
            "  GPT-5.6-Sol max · ~",
        ];
        assert!(ready(AgentKind::Codex, &reply));
    }

    // ---- the message alb typed is in the box ---------------------------------

    fn shows(kind: AgentKind, lines: &[&str], message: &str) -> bool {
        shows_message(kind, screen_of(lines).screen(), message)
    }

    #[test]
    fn a_message_typed_into_the_box_is_seen_there() {
        let message = "do these in order:\n1. add tests\n2. fix the lint";
        // codex shows the message as typed; its second line looks like an
        // option of a question, and the box is still the box
        let codex =
            ["• done", "", "› do these in order:", "  1. add tests", "  2. fix the lint", "", "  GPT-5.6-Sol max · ~"];
        assert!(!ready(AgentKind::Codex, &codex), "by its looks alone this is not an input box");
        assert!(shows(AgentKind::Codex, &codex, message));
        let claude = [RULE, "❯ do these in order:", "  1. add tests", "  2. fix the lint", RULE, "  ? for shortcuts"];
        assert!(shows(AgentKind::Claude, &claude, message));
        let agy = [RULE, "> do these in order:", "  1. add tests", RULE, "? for shortcuts"];
        assert!(shows(AgentKind::Agy, &agy, message));
    }

    #[test]
    fn a_long_message_scrolled_inside_the_box_is_still_seen_there() {
        // seen 2026-12-04 in agy 1.5: the box shows the end of a message
        // too tall for it, and "↑ 1 more lines" where its first line was
        let message = "suggest one short flag name for counting sentences. reply with the flag only\n\n(alb: this continues a conversation held in another coding agent (codex). You have not seen this part of it, oldest first:\n\nUser to claude: in playground/wc.py add a --bytes flag that prints the size of the file in bytes\nclaude replied: I added `--bytes` to `playground/wc.py`. It prints the file's size on disk with `os.path.getsize`, after the other counts.\nUser to codex: give that new flag a short form -b\ncodex changed playground/wc.py and replied: Added `-b` as an alias for `--bytes` in [playground/wc.py](/work/app/playground/wc.py:7). Verified both forms work, including flags after the filename.\n\nThe whole record is in /work/app/.alb/transcript.md.)";
        let lines = [
            " ┃ Gemini 4 Carbon now available!",
            " ┃ esc to dismiss",
            RULE,
            "> ↑ 1 more lines",
            "",
            "  (alb: this continues a conversation held in another coding agent (codex). You have not seen this part of",
            "  it, oldest first:",
            "",
            "  User to claude: in playground/wc.py add a --bytes flag that prints the size of the file in bytes",
            "  claude replied: I added `--bytes` to `playground/wc.py`. It prints the file's size on disk with",
            "  `os.path.getsize`, after the other counts.",
            "  User to codex: give that new flag a short form -b",
            "  codex changed playground/wc.py and replied: Added `-b` as an alias for `--bytes` in",
            "  [playground/wc.py](/work/app/playground/wc.py:7). Verified both forms work,",
            "  including flags after the filename.",
            "",
            "  The whole record is in /work/app/.alb/transcript.md.)",
            RULE,
            "                                                             auto · Claude Sonnet 5.5 · medium",
        ];
        assert!(!ready(AgentKind::Agy, &lines), "too tall to pass for an empty input box");
        assert!(shows(AgentKind::Agy, &lines, message));
        // the middle of one very long line, with no line of the message starting on screen
        let long = format!("fix it\n\n{}", "word ".repeat(600));
        let row = "word ".repeat(20);
        let lines = [RULE, "> ↑ 9 more lines", row.trim_end(), row.trim_end(), RULE];
        assert!(shows(AgentKind::Agy, &lines, &long));
    }

    #[test]
    fn agy_says_under_its_box_which_family_of_models_it_is_on() {
        // seen 2026-12-04 in agy 1.5: idle, at work, and in shell mode
        let idle = [RULE, ">", RULE, "? for shortcuts                              auto · Gemini 4 Neon · high"];
        let busy =
            [RULE, "> Auto mode", RULE, "esc to cancel                        auto · Claude Sonnet 5.5 · medium"];
        let shell = [RULE, "! ls", RULE, " activated bash mode · esc to cancel          auto · Gemini 4 Neon · high"];
        let family = |kind, lines: &[&str]| model_family(kind, screen_of(lines).screen());
        assert_eq!(family(AgentKind::Agy, &idle).as_deref(), Some("gemini"));
        assert_eq!(family(AgentKind::Agy, &busy).as_deref(), Some("claude"));
        assert_eq!(family(AgentKind::Agy, &shell).as_deref(), Some("gemini"));
        // nothing is read off a screen that does not end in that line, nor
        // off a CLI with one allowance for all its models
        assert_eq!(family(AgentKind::Agy, &["Do you trust this folder?", "> Yes", "  No"]), None);
        assert_eq!(family(AgentKind::Claude, &idle), None);
    }

    #[test]
    fn a_line_for_the_shell_is_seen_in_the_box_under_its_own_mark() {
        // seen 2026-12-04 in claude 2.1.336, codex 0.174.0 and agy 1.5: a
        // message that begins with "!" turns the box to shell mode, typed
        // or pasted, and the "!" stands where the prompt mark was
        let claude = [RULE, "! ls -la", RULE, "  usage · week 14%", "  ! for shell mode"];
        let codex = [
            RULE,
            "! ls -la",
            RULE,
            "  GPT-5.6-Sol max · ~/work/app",
            "                                        Shell mode · ⚠ 3 warnings · f2 to view",
        ];
        let agy = [RULE, "! ls -la", RULE, " activated bash mode · esc to cancel          auto · Gemini 4 Neon · high"];
        assert!(shows(AgentKind::Claude, &claude, "!ls -la"));
        assert!(shows(AgentKind::Codex, &codex, "!ls -la"));
        assert!(shows(AgentKind::Agy, &agy, "! ls -la"));
        // another command in the box is not this one, and a message that
        // is not for the shell is not looked for under that mark
        assert!(!shows(AgentKind::Claude, &claude, "!git status"));
        assert!(!shows(AgentKind::Claude, &claude, "ls -la"));
        // a line of a reply that begins with the mark is not the box
        let reply = ["! careful with this one", "", RULE, "❯ ", RULE];
        assert!(!shows(AgentKind::Claude, &reply, "!careful"));
    }

    #[test]
    fn a_shell_line_the_agent_has_run_is_not_taken_for_the_box() {
        // what stands in the conversation after the line was run (claude
        // 2.1.336, seen 2026-12-04), here right under a rule the agent drew
        let ran = [RULE, "! pwd", "  ⎿  /home/me/work/app", "", RULE, "❯ ", RULE, "  ? for shortcuts"];
        assert!(!shows(AgentKind::Claude, &ran, "!pwd"));
        // a command too long for one row is still in the box
        let long =
            [RULE, "! grep -rn 'a long pattern' src tests docs", "  benches examples", RULE, "  ! for shell mode"];
        assert!(shows(AgentKind::Claude, &long, "!grep -rn 'a long pattern' src tests docs benches examples"));
    }

    #[test]
    fn after_enter_only_a_box_drawn_as_a_box_can_still_hold_the_message() {
        let still = |kind, lines: &[&str], message: &str| still_shows_message(kind, screen_of(lines).screen(), message);
        // seen 2026-12-04: codex 0.174.0 had just started and dropped the
        // Enter that followed the line. The line stayed in its box.
        let dropped = [
            "⚠ Heads up, you have less than 50% of your 5h limit left. Run /status for a breakdown.",
            "",
            RULE,
            "! pwd",
            RULE,
            "  GPT-5.6-Sol max · ~/work/app",
            "                                        Shell mode · ⚠ 4 warnings · f2 to view",
        ];
        assert!(still(AgentKind::Codex, &dropped, "!pwd"));
        let waiting = [RULE, "› fix the flaky test", RULE, "  GPT-5.6-Sol max · ~/work/app"];
        assert!(still(AgentKind::Codex, &waiting, "fix the flaky test"));
        // A message that was taken stands in the conversation with the same
        // mark. With no box drawn under it, it is the lowest such line.
        let taken = ["› fix the flaky test", "", "• Working (2s • esc to interrupt)"];
        assert!(shows(AgentKind::Codex, &taken, "fix the flaky test"), "which is why this is asked apart");
        assert!(!still(AgentKind::Codex, &taken, "fix the flaky test"));
        let cleared = ["› fix the flaky test", "", RULE, "› Ask Codex to do anything", RULE];
        assert!(!still(AgentKind::Codex, &cleared, "fix the flaky test"));
    }

    #[test]
    fn the_short_note_a_cli_shows_for_a_long_paste_counts_as_the_message() {
        let message = "x".repeat(4000);
        let claude = [RULE, "❯ [Pasted text #1 +42 lines]", RULE, "  ? for shortcuts"];
        assert!(shows(AgentKind::Claude, &claude, &message));
        let codex = ["› [Pasted Content 4000 chars]", "", "  GPT-5.6-Sol max · ~"];
        assert!(shows(AgentKind::Codex, &codex, &message));
    }

    #[test]
    fn a_question_that_opened_over_the_box_does_not_show_the_message() {
        let message = "add rate limiting";
        let question = [
            "  ✨ Update available! 0.173.0 -> 0.174.0",
            "",
            "› Update now (runs `brew upgrade --cask codex`)",
            "  Skip",
            "",
            "  Press enter to continue",
        ];
        assert!(!shows(AgentKind::Codex, &question, message));
        // the same message sent earlier is still on screen, above a question
        let earlier = ["› add rate limiting", "", "• Done.", "", "› 1. Update now", "  2. Skip"];
        assert!(!shows(AgentKind::Codex, &earlier, message));
        let claude = ["❯ add rate limiting", "", "⏺ Done.", "", " Allow this command?", " ❯ 1. Yes", "   2. No"];
        assert!(!shows(AgentKind::Claude, &claude, message));
        // an empty box does not hold it either
        assert!(!shows(AgentKind::Claude, &[RULE, "❯ ", RULE], message));
        assert!(!shows(AgentKind::Other, &["> add rate limiting"], message), "no pattern is known for other programs");
    }

    #[test]
    fn codex_trust_question_is_not_ready() {
        let lines = [
            "  Folder access",
            "  Trust this folder? Codex can read, edit, and run files here.",
            "",
            "› 1. Trust and continue",
            "  2. Back to Agent Command Center",
            "",
            "  enter continue · esc back",
        ];
        assert!(!ready(AgentKind::Codex, &lines));
    }

    #[test]
    fn agy_input_box_is_ready_even_under_an_announcement() {
        let lines = [
            " ┃ Gemini 4 Carbon now available!",
            " ┃ esc to dismiss",
            RULE,
            "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            RULE,
            "? for shortcuts                                     auto · Claude Opus 5.5 · medium",
        ];
        assert!(ready(AgentKind::Agy, &lines));
    }

    #[test]
    fn agy_trust_question_is_not_ready() {
        let lines = [
            "Accessing workspace:",
            "/Users/someone/project",
            "Do you trust the contents of this project?",
            "> Yes, I trust this folder",
            "  No, exit",
            "  ↑/↓ Navigate · enter Confirm",
        ];
        assert!(!ready(AgentKind::Agy, &lines));
    }

    #[test]
    fn an_empty_or_half_drawn_screen_is_not_ready() {
        for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
            assert!(!ready(kind, &[]), "{kind:?}");
            assert!(!ready(kind, &["Loading..."]), "{kind:?}");
        }
    }

    #[test]
    fn programs_alb_does_not_know_are_left_to_the_caller() {
        // for these the caller waits for the screen to go quiet instead
        assert!(ready(AgentKind::Other, &["$ "]));
        assert!(ready(AgentKind::Gemini, &["anything"]));
    }
}
