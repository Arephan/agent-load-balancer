//! Talking to the terminal alb itself runs in.

use std::io::Write;
use std::time::{Duration, Instant};

use crate::term::HostColors;

/// Reads the colours out of a terminal's answers to the OSC 10 (text) and
/// OSC 11 (background) questions.
pub fn parse_color_replies(bytes: &[u8]) -> HostColors {
    HostColors { fg: color_reply(bytes, b"\x1b]10;"), bg: color_reply(bytes, b"\x1b]11;") }
}

fn color_reply(bytes: &[u8], prefix: &[u8]) -> Option<(u8, u8, u8)> {
    let start = bytes.windows(prefix.len()).position(|w| w == prefix)? + prefix.len();
    let rest = &bytes[start..];
    let end = rest.iter().position(|b| *b == 0x07 || *b == 0x1b).unwrap_or(rest.len());
    let spec = std::str::from_utf8(&rest[..end]).ok()?.strip_prefix("rgb:")?;

    let mut parts = spec.split('/').map(|part| {
        // One to four hex digits per channel; keep the most significant byte.
        let value = u32::from_str_radix(part, 16).ok()?;
        match part.len() {
            1 => u8::try_from(value * 17).ok(),
            2 => u8::try_from(value).ok(),
            3 => u8::try_from(value >> 4).ok(),
            4 => u8::try_from(value >> 8).ok(),
            _ => None,
        }
    });
    let rgb = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(rgb)
}

/// Asks the terminal for its text and background colours. Must run in raw
/// mode, before anything else reads the keyboard. Gives up after `patience`.
pub fn query_colors(patience: Duration) -> HostColors {
    // The third question (device attributes) is one every terminal answers,
    // so its answer marks the end even when the colour questions are ignored.
    let mut out = std::io::stdout();
    if out.write_all(b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[c").and_then(|()| out.flush()).is_err() {
        return HostColors::default();
    }

    let deadline = Instant::now() + patience;
    let mut answer = Vec::new();
    while !has_device_attributes_reply(&answer) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        let wait_ms = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: `fd` is one valid pollfd and the count passed is 1.
        if unsafe { libc::poll(&mut fd, 1, wait_ms) } <= 0 {
            break;
        }
        let mut chunk = [0u8; 256];
        // SAFETY: the pointer and length describe `chunk`, which outlives the call.
        let n = unsafe { libc::read(libc::STDIN_FILENO, chunk.as_mut_ptr().cast(), chunk.len()) };
        let Ok(n) = usize::try_from(n) else { break };
        if n == 0 {
            break;
        }
        answer.extend_from_slice(&chunk[..n]);
    }
    parse_color_replies(&answer)
}

/// True once `bytes` holds a complete `ESC [ ? ... c` answer.
fn has_device_attributes_reply(bytes: &[u8]) -> bool {
    bytes.windows(3).enumerate().any(|(i, w)| {
        w == b"\x1b[?"
            && bytes[i + 3..].iter().find(|b| !(b.is_ascii_digit() || **b == b';')).is_some_and(|b| *b == b'c')
    })
}

/// Puts text on the system clipboard, for terminals that ignore OSC 52.
pub fn copy_to_system_clipboard(text: &str) {
    #[cfg(target_os = "macos")]
    {
        use std::process::{Command, Stdio};
        if let Ok(mut child) = Command::new("pbcopy").stdin(Stdio::piped()).spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = text;
    }
}

/// What `alb __statusline <file>` does. Claude Code runs it as its status
/// line command and pipes session facts to it; the usage part is saved for
/// the quota tracker. Everything else in the input is dropped, not stored.
pub fn save_status_usage(status_json: &str, file: &std::path::Path) -> std::io::Result<()> {
    let status: serde_json::Value = serde_json::from_str(status_json).map_err(std::io::Error::other)?;
    // A session that has not had a reply yet reports no figures. The last
    // reading of another session still holds, so it is left in place.
    if !status["rate_limits"].as_object().is_some_and(|limits| !limits.is_empty()) {
        return Ok(());
    }
    let kept = serde_json::json!({ "rate_limits": status["rate_limits"] });
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let draft = file.with_extension("json.tmp");
    std::fs::write(&draft, kept.to_string())?;
    std::fs::rename(draft, file)
}

/// The one line `alb __statusline` prints, which Claude Code shows under its
/// input box: how full Claude's own usage windows are.
pub fn status_line_text(status_json: &str) -> String {
    let status: serde_json::Value = serde_json::from_str(status_json).unwrap_or_default();
    let parts: Vec<String> = [("five_hour", "5h"), ("seven_day", "week")]
        .into_iter()
        .filter_map(|(key, label)| {
            let used = status["rate_limits"][key]["used_percentage"].as_f64()?;
            Some(format!("{label} {used:.0}%"))
        })
        .collect();
    if parts.is_empty() {
        // Claude Code draws this row whatever is printed, so say why it has
        // no figures yet instead of leaving a blank line.
        "usage · shown after the first reply".to_string()
    } else {
        format!("usage · {}", parts.join(" · "))
    }
}

/// Base64, for handing copied text to the terminal's clipboard (OSC 52).
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_colours_are_read_from_one_reply() {
        let reply = b"\x1b]10;rgb:cdcd/d6d6/f4f4\x1b\\\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\\x1b[?62;22c";
        assert_eq!(
            parse_color_replies(reply),
            HostColors { fg: Some((0xcd, 0xd6, 0xf4)), bg: Some((0x1e, 0x1e, 0x2e)) }
        );
    }

    #[test]
    fn bell_terminated_and_short_forms_are_understood() {
        assert_eq!(parse_color_replies(b"\x1b]11;rgb:ff/80/00\x07").bg, Some((0xff, 0x80, 0x00)));
        assert_eq!(parse_color_replies(b"\x1b]11;rgb:f/8/0\x07").bg, Some((0xff, 0x88, 0x00)));
    }

    #[test]
    fn a_terminal_that_answers_only_one_question_leaves_the_other_unknown() {
        let colors = parse_color_replies(b"\x1b]11;rgb:0000/0000/0000\x07\x1b[?1;2c");
        assert_eq!(colors, HostColors { fg: None, bg: Some((0, 0, 0)) });
    }

    #[test]
    fn noise_gives_no_colours() {
        assert_eq!(parse_color_replies(b"\x1b[?1;2c"), HostColors::default());
        assert_eq!(parse_color_replies(b"\x1b]11;rgb:zz/zz/zz\x07"), HostColors::default());
        assert_eq!(parse_color_replies(b"\x1b]11;rgb:12/34\x07"), HostColors::default());
        assert_eq!(parse_color_replies(b""), HostColors::default());
    }

    #[test]
    fn the_status_line_helper_keeps_usage_and_nothing_else() {
        let dir = crate::workspace::testdir::TestDir::new("statusline");
        let file = dir.path().join("deep/claude-usage.json");
        let input = r#"{"cwd":"/private/project","model":{"id":"m"},"rate_limits":{"five_hour":{"used_percentage":12,"resets_at":1900000000}}}"#;
        save_status_usage(input, &file).unwrap();
        let saved = std::fs::read_to_string(&file).unwrap();
        assert!(!saved.contains("/private/project"), "{saved}");
        let usage = crate::transcript::claude_usage(&saved, "claude").expect("usage can be read back");
        assert!(matches!(usage, crate::quota::Signal::Usage { windows, .. } if windows[0].used_percent == 12.0));
        assert!(save_status_usage("not json", &file).is_err());
    }

    #[test]
    fn a_status_without_usage_figures_does_not_wipe_the_ones_already_saved() {
        // seen 2026-12-04: a session that had just started reported no
        // figures yet, and the last good reading was replaced by nothing
        let dir = crate::workspace::testdir::TestDir::new("statusline");
        let file = dir.path().join("claude-usage.json");
        let known = r#"{"rate_limits":{"seven_day":{"used_percentage":57,"resets_at":1900000000}}}"#;
        save_status_usage(known, &file).unwrap();
        let saved = std::fs::read_to_string(&file).unwrap();
        for nothing in [r#"{"model":{"id":"m"}}"#, r#"{"rate_limits":null}"#, r#"{"rate_limits":{}}"#] {
            save_status_usage(nothing, &file).unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), saved, "after {nothing}");
        }
        // and with nothing saved before, nothing is written
        let fresh = dir.path().join("fresh.json");
        save_status_usage(r#"{"model":{"id":"m"}}"#, &fresh).unwrap();
        assert!(!fresh.exists());
    }

    #[test]
    fn the_status_line_shows_the_usage_windows_that_are_known() {
        let both = r#"{"rate_limits":{"five_hour":{"used_percentage":12.4,"resets_at":1900000000},"seven_day":{"used_percentage":57,"resets_at":1900000000}}}"#;
        assert_eq!(status_line_text(both), "usage · 5h 12% · week 57%");
        let week = r#"{"rate_limits":{"seven_day":{"used_percentage":57,"resets_at":1900000000}}}"#;
        assert_eq!(status_line_text(week), "usage · week 57%");
    }

    #[test]
    fn the_status_line_is_never_left_blank() {
        // Claude Code draws the row either way; an empty one looks broken
        assert_eq!(status_line_text(r#"{"model":{"id":"m"}}"#), "usage · shown after the first reply");
        assert_eq!(status_line_text("not json"), "usage · shown after the first reply");
    }

    #[test]
    fn base64_matches_the_standard_alphabet_and_padding() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
    }
}
