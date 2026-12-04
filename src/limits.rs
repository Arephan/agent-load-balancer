//! Limit and login notices read off an agent's screen.
//!
//! Claude Code and Codex record these in their session logs, which is the
//! better source and the one alb uses for them. agy and Gemini CLI leave
//! nothing readable on disk, so for those two the screen is all there is.
//! A notice counts only in the form the CLI itself prints it.

use crate::config::AgentKind;
use crate::quota::Signal;

/// The newest limit or login notice on screen, with the line it was read
/// from so the caller can tell a new notice from one it has already seen.
pub fn screen_signal(kind: AgentKind, agent: &str, screen: &vt100::Screen, now: u64) -> Option<(Signal, String)> {
    if !matches!(kind, AgentKind::Agy | AgentKind::Gemini) {
        return None;
    }
    let rows: Vec<String> = screen.rows(0, screen.size().1.get()).collect();
    rows.iter().rev().find_map(|row| {
        let line = row.trim_end();
        // The CLI prints its own notices at the left edge behind a warning
        // sign. The same words quoted in a reply or in a file are indented
        // or follow other text, and do not count.
        let notice = line.strip_prefix("⚠ ")?;
        let agent = agent.to_string();
        let limit = ["Individual quota reached", "You have exhausted your quota", "Usage limit reached"];
        if limit.iter().any(|start| notice.starts_with(start)) {
            let resets_at = notice
                .split_once("Resets in ")
                .and_then(|(_, rest)| parse_span(rest.split_whitespace().next()?))
                .map(|secs| now + secs);
            let what = notice.split('.').next().unwrap_or(notice).to_string();
            Some((Signal::LimitHit { agent, resets_at, what }, line.to_string()))
        } else if notice.starts_with("User is not logged in") {
            Some((Signal::LoginNeeded { agent }, line.to_string()))
        } else {
            None
        }
    })
}

/// Seconds in a span written like `133h16m4s`, `45m` or `2h`.
pub fn parse_span(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut digits = String::new();
    let mut parts = 0;
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => break,
        };
        if digits.is_empty() {
            break;
        }
        total += digits.parse::<u64>().ok()? * unit;
        digits.clear();
        parts += 1;
    }
    (parts > 0).then_some(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::{Emulator, HostColors};

    const NOW: u64 = 1_800_000_000;

    fn read(kind: AgentKind, lines: &[&str]) -> Option<(Signal, String)> {
        let mut emu = Emulator::new(30, 120, 0, HostColors::default());
        emu.feed(lines.join("\r\n").as_bytes());
        screen_signal(kind, "agy", emu.screen(), NOW)
    }

    #[test]
    fn spans_are_read_in_seconds() {
        assert_eq!(parse_span("133h16m4s"), Some(133 * 3600 + 16 * 60 + 4));
        assert_eq!(parse_span("45m"), Some(2700));
        assert_eq!(parse_span("2h"), Some(7200));
        assert_eq!(parse_span("10s."), Some(10));
        assert_eq!(parse_span("soon"), None);
        assert_eq!(parse_span(""), None);
    }

    #[test]
    fn agy_quota_notice_gives_the_reset_time() {
        // as printed by agy 1.5.22 on 2026-12-02
        let lines = [
            "> what is 4+4? reply with only the number",
            "⚠ Sign-in update needed",
            "  ⎿  Your sign-in is missing permissions that are now required, so some requests may fail.",
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 133h16m4s.",
            "Error ID: 67f66cbc",
        ];
        let (signal, line) = read(AgentKind::Agy, &lines).unwrap();
        assert_eq!(
            signal,
            Signal::LimitHit {
                agent: "agy".into(),
                resets_at: Some(NOW + 133 * 3600 + 16 * 60 + 4),
                what: "Individual quota reached".into()
            }
        );
        assert!(line.contains("133h16m4s"), "{line}");
    }

    #[test]
    fn the_newest_notice_on_screen_is_the_one_reported() {
        let lines = [
            "⚠ Individual quota reached. Please upgrade your subscription. Resets in 2h.",
            "> try again",
            "⚠ Individual quota reached. Please upgrade your subscription. Resets in 1h59m.",
        ];
        let (signal, _) = read(AgentKind::Agy, &lines).unwrap();
        assert_eq!(
            signal,
            Signal::LimitHit {
                agent: "agy".into(),
                resets_at: Some(NOW + 7140),
                what: "Individual quota reached".into()
            }
        );
    }

    #[test]
    fn a_sign_in_warning_alone_is_not_a_failure() {
        // agy says requests "may" fail; it has not refused anything yet
        assert_eq!(read(AgentKind::Agy, &["⚠ Sign-in update needed", "  ⎿  Run /logout to sign in again."]), None);
    }

    #[test]
    fn agy_logged_out_notice_asks_for_a_login() {
        let (signal, _) = read(AgentKind::Agy, &["⚠ User is not logged in"]).unwrap();
        assert_eq!(signal, Signal::LoginNeeded { agent: "agy".into() });
    }

    #[test]
    fn the_same_words_inside_a_conversation_are_not_a_notice() {
        // an agent quoting the message, or a file that contains it
        let lines = [
            "  The error says: Individual quota reached. Resets in 2h.",
            "> why did I see ⚠ Individual quota reached earlier?",
        ];
        assert_eq!(read(AgentKind::Agy, &lines), None);
    }

    #[test]
    fn claude_and_codex_screens_are_not_read_for_limits() {
        // their logs say it with certainty; the screen would only add doubt
        let lines = ["⚠ Individual quota reached. Resets in 2h."];
        assert_eq!(read(AgentKind::Claude, &lines), None);
        assert_eq!(read(AgentKind::Codex, &lines), None);
        assert_eq!(read(AgentKind::Other, &lines), None);
    }
}
