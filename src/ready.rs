//! Tells an agent's input box from the questions it can open on.
//!
//! Each CLI can start on "trust this folder?", "update now?" or a notice,
//! with a default answer that Enter would confirm. alb types a task only
//! when the place to type is actually on screen.
//!
//! The patterns come from screens seen on 2026-12-02 (claude 2.1.334,
//! codex 0.173.0, agy 1.5.22). When a CLI changes its look, the worst case
//! is "not ready": alb then leaves the task in the prompt bar and says so.

use crate::config::AgentKind;

/// True when the agent's own input box is showing.
pub fn input_ready(kind: AgentKind, screen: &vt100::Screen) -> bool {
    let rows: Vec<String> = screen.rows(0, screen.size().1.get()).collect();
    match kind {
        // Claude Code can show a question or a menu above its input box
        // and give the keys to that; Enter would then pick a choice.
        AgentKind::Claude => boxed_prompt(&rows, '❯').is_some_and(|at| !has_choices(&rows[..at], '❯')),
        AgentKind::Agy => boxed_prompt(&rows, '>').is_some(),
        AgentKind::Codex => codex_composer(&rows),
        // No pattern known. The caller waits for a quiet screen instead.
        AgentKind::Gemini | AgentKind::Other => true,
    }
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
/// front of a numbered option.
fn codex_composer(rows: &[String]) -> bool {
    let numbered = |text: &str| {
        let text = text.trim_start();
        let digits = text.chars().take_while(char::is_ascii_digit).count();
        digits > 0 && text[digits..].starts_with(". ")
    };
    rows.iter().enumerate().any(|(i, row)| {
        row.strip_prefix("› ").is_some_and(|typed| !numbered(typed))
            && !rows[i + 1..].iter().find(|below| !below.trim().is_empty()).is_some_and(|below| numbered(below))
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
