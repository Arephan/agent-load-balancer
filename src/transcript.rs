//! Reads the session logs the agent CLIs already keep on disk and turns
//! them into one plain record of the conversation, whichever vendor it
//! happened in.
//!
//! These logs belong to the user and hold no login material. alb reads
//! them; it never writes to them.

use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::quota::{Signal, Window};

/// One thing that happened in a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// Timestamp as written in the log (ISO 8601), or empty.
    pub at: String,
    pub kind: TurnKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnKind {
    /// Something the user typed.
    User(String),
    /// Something the agent said to the user.
    Assistant(String),
    /// Something the agent did. Only a one-line summary is kept: tool output
    /// can be huge and can hold secrets.
    Tool { name: String, detail: String, file: Option<String> },
}

/// How the paragraph alb adds to a planning task begins. Kept here so the
/// same words are used when sending it and when leaving it out of the
/// record of what the user asked.
pub const PLAN_NOTE: &str = "This is a planning task. Do not change any project files yet.";

/// How the note begins that alb adds to a message it sends to an agent
/// other than the one the conversation was with.
pub const MOVED_NOTE: &str = "(alb: this continues a conversation held in another coding agent";

/// What the user asked, without the paragraph alb appended to it.
fn as_asked(text: &str) -> &str {
    let text = text.split_once(PLAN_NOTE).map_or(text, |(asked, _)| asked);
    text.split_once(MOVED_NOTE).map_or(text, |(asked, _)| asked).trim()
}

const DETAIL_LIMIT: usize = 160;

/// Squeezes text onto one line of at most `limit` characters.
fn one_line(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let mut cut: String = flat.chars().take(limit - 1).collect();
    cut.push('…');
    cut
}

fn turn(at: &str, kind: TurnKind) -> Turn {
    Turn { at: at.to_string(), kind }
}

/// Turns found in one line of a Claude Code session file.
pub fn parse_claude_line(line: &str) -> Vec<Turn> {
    let Ok(record) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    // Subagent transcripts and text the CLI injected are not the conversation.
    if record["isSidechain"] == true || record["isMeta"] == true {
        return Vec::new();
    }
    let at = record["timestamp"].as_str().unwrap_or("");
    let content = &record["message"]["content"];

    match record["type"].as_str() {
        Some("user") => {
            let origin = record["origin"]["kind"].as_str();
            if origin.is_some_and(|kind| kind != "human") {
                return Vec::new();
            }
            let text = match content {
                Value::String(text) => text.clone(),
                Value::Array(blocks) => blocks
                    .iter()
                    .filter(|block| block["type"] == "text")
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            let text = text.trim();
            // Older logs have no origin field. There, text wrapped in a tag
            // (<command-name>, <task-notification>, ...) came from the CLI.
            if text.is_empty() || (origin.is_none() && text.starts_with('<')) {
                return Vec::new();
            }
            vec![turn(at, TurnKind::User(as_asked(text).to_string()))]
        }
        Some("assistant") => content
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|block| match block["type"].as_str()? {
                "text" => {
                    let text = block["text"].as_str()?.trim();
                    (!text.is_empty()).then(|| turn(at, TurnKind::Assistant(text.to_string())))
                }
                "tool_use" => Some(turn(at, claude_tool(block))),
                // Thinking is signed for one vendor's model and is not for sharing.
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn claude_tool(block: &Value) -> TurnKind {
    const DETAIL_KEYS: [&str; 9] =
        ["command", "file_path", "notebook_path", "pattern", "url", "query", "prompt", "description", "skill"];
    const WRITING_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];

    let name = block["name"].as_str().unwrap_or("tool").to_string();
    let input = &block["input"];
    let detail = DETAIL_KEYS
        .into_iter()
        .find_map(|key| input[key].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| input.to_string());
    let file = WRITING_TOOLS
        .contains(&name.as_str())
        .then(|| input["file_path"].as_str().or(input["notebook_path"].as_str()))
        .flatten()
        .map(str::to_string);
    TurnKind::Tool { name, detail: one_line(&detail, DETAIL_LIMIT), file }
}

/// Turns found in one line of a Codex rollout file.
pub fn parse_codex_line(line: &str) -> Vec<Turn> {
    let Ok(record) = serde_json::from_str::<Value>(line) else { return Vec::new() };
    let at = record["timestamp"].as_str().unwrap_or("");
    let payload = &record["payload"];
    let text_of = |key: &str| payload[key].as_str().map(str::trim).filter(|text| !text.is_empty());

    // Codex writes each message twice: once as the model saw it (wrapped in
    // injected context) and once as the interface showed it. The interface
    // copy is the clean one.
    match (record["type"].as_str(), payload["type"].as_str()) {
        (Some("event_msg"), Some("user_message")) => {
            text_of("message").map(|text| turn(at, TurnKind::User(as_asked(text).to_string()))).into_iter().collect()
        }
        (Some("event_msg"), Some("agent_message")) => {
            text_of("message").map(|text| turn(at, TurnKind::Assistant(text.to_string()))).into_iter().collect()
        }
        // Since codex 0.173 messages are logged as finished "items" instead.
        (Some("event_msg"), Some("item_completed")) => {
            let item = &payload["item"];
            let text = item["content"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let text = text.trim();
            let kind = match item["type"].as_str() {
                _ if text.is_empty() => None,
                Some("UserMessage") => Some(TurnKind::User(as_asked(text).to_string())),
                Some("AgentMessage") => Some(TurnKind::Assistant(text.to_string())),
                _ => None,
            };
            kind.map(|kind| turn(at, kind)).into_iter().collect()
        }
        (Some("event_msg"), Some("patch_apply_end")) if payload["success"] == true => payload["changes"]
            .as_object()
            .into_iter()
            .flat_map(|changes| changes.keys())
            .map(|path| {
                turn(at, TurnKind::Tool { name: "apply_patch".into(), detail: path.clone(), file: Some(path.clone()) })
            })
            .collect(),
        (Some("response_item"), Some(kind @ ("custom_tool_call" | "function_call"))) => {
            let input = payload[if kind == "function_call" { "arguments" } else { "input" }].as_str().unwrap_or("");
            let name = payload["name"].as_str().unwrap_or("tool").to_string();
            vec![turn(at, TurnKind::Tool { name, detail: one_line(input, DETAIL_LIMIT), file: None })]
        }
        _ => Vec::new(),
    }
}

/// The folder a Codex rollout was recorded in and when it began, read from
/// its first line.
pub fn codex_session_start(first_line: &str) -> Option<(PathBuf, String)> {
    let record = serde_json::from_str::<Value>(first_line).ok()?;
    if record["type"] != "session_meta" {
        return None;
    }
    let payload = &record["payload"];
    let began = payload["timestamp"].as_str().or(record["timestamp"].as_str())?;
    Some((PathBuf::from(payload["cwd"].as_str()?), began.to_string()))
}

/// What one line of a Claude Code session file says about the subscription.
pub fn claude_signal(line: &str, agent: &str) -> Option<Signal> {
    let record = serde_json::from_str::<Value>(line).ok()?;
    if record["type"] != "assistant" || record["isSidechain"] == true {
        return None;
    }
    let agent = agent.to_string();
    // A refused request is logged as a reply from a made-up model, with the
    // reason and, for limits, the reset time alongside.
    if record["isApiErrorMessage"] == true {
        return match record["error"].as_str()? {
            "rate_limit" => {
                let resets_at = record["quotaLimits"]["resetsAt"]
                    .as_u64()
                    .or(record["apiErrorParams"]["rate_limit_info"]["resetsAt"].as_u64());
                let shown = record["message"]["content"][0]["text"].as_str().unwrap_or("usage limit reached");
                Some(Signal::LimitHit { agent, resets_at, what: shown.lines().next().unwrap_or(shown).to_string() })
            }
            "authentication_failed" => Some(Signal::LoginNeeded { agent }),
            _ => None,
        };
    }
    record["message"]["model"].as_str().is_some_and(|model| model != "<synthetic>").then_some(Signal::Working { agent })
}

/// What one line of a Codex rollout file says about the subscription.
pub fn codex_signal(line: &str, agent: &str) -> Option<Signal> {
    let record = serde_json::from_str::<Value>(line).ok()?;
    if record["type"] != "event_msg" {
        return None;
    }
    let agent = agent.to_string();
    let payload = &record["payload"];
    match payload["type"].as_str()? {
        // Codex writes how full each window is after every request.
        "token_count" => {
            let windows: Vec<Window> = ["primary", "secondary"]
                .iter()
                .filter_map(|which| {
                    let window = &payload["rate_limits"][which];
                    Some(Window {
                        minutes: u32::try_from(window["window_minutes"].as_u64()?).ok()?,
                        used_percent: window["used_percent"].as_f64()? as f32,
                        resets_at: window["resets_at"].as_u64()?,
                    })
                })
                .collect();
            (!windows.is_empty()).then_some(Signal::Usage { agent, windows })
        }
        "task_complete" | "turn_aborted" => {
            let error = &payload["error"];
            let info = &error["codex_error_info"];
            (info == "usage_limit_exceeded" || info.get("usage_limit_exceeded").is_some()).then(|| Signal::LimitHit {
                agent,
                resets_at: None,
                what: error["message"].as_str().unwrap_or("usage limit reached").to_string(),
            })
        }
        "agent_message" => Some(Signal::Working { agent }),
        "item_completed" if payload["item"]["type"] == "AgentMessage" => Some(Signal::Working { agent }),
        _ => None,
    }
}

/// Usage windows from what Claude Code passes to a status line command.
pub fn claude_usage(status_json: &str, agent: &str) -> Option<Signal> {
    let status = serde_json::from_str::<Value>(status_json).ok()?;
    let windows: Vec<Window> = [("five_hour", 300), ("seven_day", 10_080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            let window = &status["rate_limits"][key];
            Some(Window {
                minutes,
                used_percent: window["used_percentage"].as_f64()? as f32,
                resets_at: window["resets_at"].as_u64()?,
            })
        })
        .collect();
    (!windows.is_empty()).then(|| Signal::Usage { agent: agent.to_string(), windows })
}

/// Usage per family of models from the output of `agy usage --json`. Each
/// signal is addressed to `<agent>:<family>`.
pub fn agy_usage(output: &str, agent: &str) -> Vec<Signal> {
    let Ok(report) = serde_json::from_str::<Value>(output) else { return Vec::new() };
    let groups = report["command"]["data"]["groups"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut signals = Vec::new();
    for group in groups {
        let windows: Vec<Window> = group["buckets"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            // agy switches a window off while another one is exhausted.
            .filter(|bucket| bucket["disabled"] != true)
            .filter_map(|bucket| {
                let minutes = match bucket["window"].as_str()? {
                    "weekly" => 10_080,
                    "5h" => 300,
                    _ => return None,
                };
                let left = bucket["remaining_fraction"].as_f64()?;
                let resets_at = parse_utc(bucket["reset_time"].as_str()?)?;
                Some(Window { minutes, used_percent: ((1.0 - left) * 100.0) as f32, resets_at })
            })
            .collect();
        if windows.is_empty() {
            continue;
        }
        // A group is named after the models in it ("Gemini Models",
        // "Claude and GPT models"); model ids begin with the same words.
        let name = group["name"].as_str().unwrap_or("").to_lowercase();
        for family in ["gemini", "claude", "gpt"].into_iter().filter(|family| name.contains(family)) {
            signals.push(Signal::Usage { agent: format!("{agent}:{family}"), windows: windows.clone() });
        }
    }
    signals
}

/// Seconds since 1970 for a UTC timestamp like `2026-12-02T19:52:58.123Z`.
pub fn parse_utc(at: &str) -> Option<u64> {
    let number = |range: std::ops::Range<usize>| at.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (number(0..4)?, number(5..7)?, number(8..10)?);
    let (hour, minute, second) = (number(11..13)?, number(14..16)?, number(17..19)?);
    if at.as_bytes().get(10) != Some(&b'T') || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days since 1970-01-01 in the Gregorian calendar (Howard Hinnant's
    // days_from_civil), counting years from March so leap days come last.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    u64::try_from(days * 86_400 + hour * 3_600 + minute * 60 + second).ok()
}

/// "2026-12-02T19:52:01.000Z" as "2026-12-02 19:52 UTC". The CLIs log in UTC.
fn clock(at: &str) -> Option<String> {
    let (date, time) = (at.get(..10)?, at.get(11..16)?);
    (at.as_bytes().get(10) == Some(&b'T')).then(|| format!("{date} {time} UTC"))
}

/// One turn as it is written to `transcript.md`.
pub fn render_turn(agent: &str, turn: &Turn) -> String {
    let when = clock(&turn.at).map(|clock| format!(" · {clock}")).unwrap_or_default();
    match &turn.kind {
        TurnKind::User(text) => format!("\n**You** to {agent}{when}\n\n{text}\n"),
        TurnKind::Assistant(text) => format!("\n**{agent}**{when}\n\n{text}\n"),
        TurnKind::Tool { name, detail, .. } => format!("- {agent} ran {name}: `{detail}`\n"),
    }
}

/// The line under which agents and people keep their own notes in
/// `state.md`. alb rewrites everything above it and never what is below.
pub const NOTES_MARKER: &str = "<!-- alb rewrites everything above this line. Notes below it are kept. -->";

fn cut(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut short: String = text.chars().take(limit).collect();
    short.push_str("\n[cut here, the rest is in transcript.md]");
    short
}

/// Builds `state.md`: where the work stands, for an agent that is taking
/// over. `turns` is oldest first, each with the agent it happened in.
/// `previous` is the current file, whose notes are carried over.
pub fn build_state(project: &Path, turns: &[(String, Turn)], previous: &str) -> String {
    const COMMAND_TOOLS: [&str; 5] = ["Bash", "exec", "shell", "exec_command", "local_shell"];
    let when = |turn: &Turn| clock(&turn.at).map(|clock| format!(", {clock}")).unwrap_or_default();

    let mut out = format!(
        "# Where this work stands\n\nProject: {}\n\nWritten by alb from the agents' own session logs. \
         The whole conversation is in transcript.md next to this file.\n",
        project.display()
    );

    let requests: Vec<(&String, &Turn, &String)> = turns
        .iter()
        .rev()
        .filter_map(|(agent, turn)| match &turn.kind {
            TurnKind::User(text) => Some((agent, turn, text)),
            _ => None,
        })
        .collect();

    out.push_str("\n## Latest request\n\n");
    match requests.first() {
        None => out.push_str("Nothing has been asked yet.\n"),
        Some((agent, turn, text)) => {
            out.push_str(&format!("Asked in {agent}{}:\n\n", when(turn)));
            for line in cut(text, 2000).lines() {
                out.push_str(&format!("> {line}\n"));
            }
        }
    }

    let last_reply = turns.iter().rev().find_map(|(agent, turn)| match &turn.kind {
        TurnKind::Assistant(text) => Some((agent, turn, text)),
        _ => None,
    });
    if let Some((agent, turn, text)) = last_reply {
        out.push_str(&format!("\n## Last reply\n\nFrom {agent}{}:\n\n{}\n", when(turn), cut(text, 3000)));
    }

    if requests.len() > 1 {
        out.push_str("\n## Earlier requests\n\nNewest first.\n\n");
        for (agent, turn, text) in requests.iter().skip(1).take(8) {
            out.push_str(&format!("- {agent}{}: {}\n", when(turn), one_line(text, 200)));
        }
    }

    let mut files: Vec<(String, &String)> = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    for (agent, turn) in turns.iter().rev() {
        let TurnKind::Tool { name, detail, file } = &turn.kind else { continue };
        match file {
            Some(path) => {
                let shown = Path::new(path).strip_prefix(project).map_or(path.clone(), |p| p.display().to_string());
                if files.len() < 30 && !files.iter().any(|(seen, _)| *seen == shown) {
                    files.push((shown, agent));
                }
            }
            None if COMMAND_TOOLS.contains(&name.as_str()) && commands.len() < 10 => {
                commands.push(format!("- `{detail}` ({agent})\n"));
            }
            None => {}
        }
    }
    if !files.is_empty() {
        out.push_str("\n## Files changed\n\nNewest first.\n\n");
        for (path, agent) in files {
            out.push_str(&format!("- {path} ({agent})\n"));
        }
    }
    if !commands.is_empty() {
        out.push_str("\n## Commands run\n\nNewest first.\n\n");
        out.extend(commands);
    }

    let notes = previous.split_once(NOTES_MARKER).map_or("", |(_, notes)| notes.strip_prefix('\n').unwrap_or(notes));
    out.push_str(&format!("\n## Notes\n\n{NOTES_MARKER}\n{notes}"));
    out
}

/// Follows a file that another program appends to.
pub struct Tail {
    path: PathBuf,
    offset: u64,
}

impl Tail {
    pub fn new(path: PathBuf) -> Tail {
        Tail { path, offset: 0 }
    }

    /// Complete lines added since the last call. A line still being written
    /// is left for next time.
    pub fn read_new_lines(&mut self) -> io::Result<Vec<String>> {
        let mut file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        if file.metadata()?.len() < self.offset {
            // Shorter than what was already read: a different file now.
            self.offset = 0;
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut added = Vec::new();
        file.read_to_end(&mut added)?;

        let Some(last_newline) = added.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(Vec::new());
        };
        self.offset += last_newline as u64 + 1;
        Ok(String::from_utf8_lossy(&added[..last_newline]).lines().map(str::to_string).collect())
    }
}

/// A random version 4 UUID, for naming a new Claude Code session.
pub fn new_session_id() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testdir::TestDir;
    use std::io::Write;

    fn kinds(turns: Vec<Turn>) -> Vec<TurnKind> {
        turns.into_iter().map(|t| t.kind).collect()
    }
    fn user(s: &str) -> TurnKind {
        TurnKind::User(s.into())
    }
    fn assistant(s: &str) -> TurnKind {
        TurnKind::Assistant(s.into())
    }
    fn tool(name: &str, detail: &str, file: Option<&str>) -> TurnKind {
        TurnKind::Tool { name: name.into(), detail: detail.into(), file: file.map(str::to_string) }
    }

    // ---- Claude Code -----------------------------------------------------

    #[test]
    fn claude_user_prompt_is_a_user_turn_with_its_timestamp() {
        let line = r#"{"type":"user","timestamp":"2026-12-02T19:52:01.000Z","origin":{"kind":"human"},"message":{"role":"user","content":"add rate limiting"}}"#;
        assert_eq!(
            parse_claude_line(line),
            [Turn { at: "2026-12-02T19:52:01.000Z".into(), kind: user("add rate limiting") }]
        );
    }

    #[test]
    fn claude_user_prompt_given_as_text_blocks_is_joined() {
        let line = r#"{"type":"user","origin":{"kind":"human"},"message":{"content":[{"type":"text","text":"first"},{"type":"image","source":{}},{"type":"text","text":"second"}]}}"#;
        assert_eq!(kinds(parse_claude_line(line)), [user("first\nsecond")]);
    }

    #[test]
    fn the_instruction_alb_adds_to_a_planning_task_is_not_part_of_what_the_user_asked() {
        let typed = format!("plan the cache layer\n\n{PLAN_NOTE} Write the plan to /repo/.alb/plans/x.md, then stop.");
        let claude = serde_json::json!({"type": "user", "origin": {"kind": "human"}, "message": {"content": typed}});
        assert_eq!(kinds(parse_claude_line(&claude.to_string())), [user("plan the cache layer")]);
        let codex = serde_json::json!({"type": "event_msg", "payload": {"type": "user_message", "message": typed}});
        assert_eq!(kinds(parse_codex_line(&codex.to_string())), [user("plan the cache layer")]);
    }

    #[test]
    fn the_note_alb_adds_when_a_conversation_changes_agent_is_not_part_of_what_the_user_asked() {
        let typed = format!("now add tests\n\n{MOVED_NOTE} (claude). If the request depends on it, check git status.)");
        let codex = serde_json::json!({"type": "event_msg", "payload": {"type": "user_message", "message": typed}});
        assert_eq!(kinds(parse_codex_line(&codex.to_string())), [user("now add tests")]);
    }

    #[test]
    fn claude_tool_results_are_not_copied() {
        let line = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"SECRET=abc"}]}}"#;
        assert_eq!(parse_claude_line(line), []);
    }

    #[test]
    fn claude_records_the_user_did_not_type_are_skipped() {
        let meta = r#"{"type":"user","isMeta":true,"message":{"content":"injected caveat"}}"#;
        let subagent =
            r#"{"type":"user","isSidechain":true,"origin":{"kind":"human"},"message":{"content":"subagent prompt"}}"#;
        let machine =
            r#"{"type":"user","origin":{"kind":"task-notification"},"message":{"content":"background task done"}}"#;
        let wrapped = r#"{"type":"user","message":{"content":"<command-name>/clear</command-name>"}}"#;
        for line in [meta, subagent, machine, wrapped] {
            assert_eq!(parse_claude_line(line), [], "{line}");
        }
    }

    #[test]
    fn claude_older_logs_without_an_origin_field_still_count_as_typed() {
        let line = r#"{"type":"user","message":{"content":"hello"}}"#;
        assert_eq!(kinds(parse_claude_line(line)), [user("hello")]);
    }

    #[test]
    fn claude_reply_text_is_kept_and_thinking_is_dropped() {
        let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done, tests pass."}]}}"#;
        let thinking =
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"private","signature":"x"}]}}"#;
        assert_eq!(kinds(parse_claude_line(text)), [assistant("Done, tests pass.")]);
        assert_eq!(parse_claude_line(thinking), []);
    }

    #[test]
    fn claude_tool_calls_become_one_line_summaries() {
        let bash = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test\n--all","description":"Run tests"}}]}}"#;
        let edit = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"/repo/src/app.rs","old_string":"a","new_string":"b"}}]}}"#;
        let read = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/repo/README.md"}}]}}"#;
        let grep = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Grep","input":{"pattern":"TODO","path":"src"}}]}}"#;
        assert_eq!(kinds(parse_claude_line(bash)), [tool("Bash", "cargo test --all", None)]);
        assert_eq!(kinds(parse_claude_line(edit)), [tool("Edit", "/repo/src/app.rs", Some("/repo/src/app.rs"))]);
        // reading a file does not change it
        assert_eq!(kinds(parse_claude_line(read)), [tool("Read", "/repo/README.md", None)]);
        assert_eq!(kinds(parse_claude_line(grep)), [tool("Grep", "TODO", None)]);
    }

    #[test]
    fn long_tool_details_are_cut_short() {
        let long = "x".repeat(500);
        let line = format!(
            r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Bash","input":{{"command":"{long}"}}}}]}}}}"#
        );
        let TurnKind::Tool { detail, .. } = &parse_claude_line(&line)[0].kind else { panic!() };
        assert_eq!(detail.chars().count(), 160);
        assert!(detail.ends_with('…'));
    }

    #[test]
    fn claude_bookkeeping_and_broken_lines_are_ignored() {
        for line in [
            r#"{"type":"file-history-snapshot","snapshot":{}}"#,
            r#"{"type":"system","subtype":"turn_duration"}"#,
            "not json",
            "",
            "{}",
        ] {
            assert_eq!(parse_claude_line(line), [], "{line:?}");
        }
    }

    // ---- Codex -----------------------------------------------------------

    #[test]
    fn codex_user_and_agent_messages_come_from_the_interface_events() {
        let user_line = r#"{"timestamp":"2026-12-02T19:53:00Z","type":"event_msg","payload":{"type":"user_message","message":"fix the tests","images":[]}}"#;
        let agent_line = r#"{"timestamp":"2026-12-02T19:53:09Z","type":"event_msg","payload":{"type":"agent_message","message":"Fixed.","phase":"final"}}"#;
        assert_eq!(
            parse_codex_line(user_line),
            [Turn { at: "2026-12-02T19:53:00Z".into(), kind: user("fix the tests") }]
        );
        assert_eq!(kinds(parse_codex_line(agent_line)), [assistant("Fixed.")]);
    }

    #[test]
    fn codex_0_173_records_messages_as_completed_items() {
        // codex 0.173 dropped the user_message and agent_message events
        let user_line = r#"{"timestamp":"2026-12-02T20:14:05Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","id":"1","content":[{"type":"text","text":"fix the tests","text_elements":[]}]}}}"#;
        let agent_line = r#"{"timestamp":"2026-12-02T20:14:07Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","id":"2","phase":"final_answer","content":[{"type":"Text","text":"Fixed."}]}}}"#;
        let other = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"Reasoning","id":"3","content":[{"type":"Text","text":"private"}]}}}"#;
        assert_eq!(
            parse_codex_line(user_line),
            [Turn { at: "2026-12-02T20:14:05Z".into(), kind: user("fix the tests") }]
        );
        assert_eq!(kinds(parse_codex_line(agent_line)), [assistant("Fixed.")]);
        assert_eq!(parse_codex_line(other), []);
    }

    #[test]
    fn codex_model_facing_copies_of_messages_are_not_counted_twice() {
        // the same text also appears as a response_item, wrapped in injected context
        let line = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>...</environment_context>"}]}}"#;
        assert_eq!(parse_codex_line(line), []);
    }

    #[test]
    fn codex_tool_calls_become_one_line_summaries() {
        let exec = r#"{"type":"response_item","payload":{"type":"custom_tool_call","call_id":"c1","name":"exec","input":"cargo test\nsecond line"}}"#;
        let func = r#"{"type":"response_item","payload":{"type":"function_call","call_id":"c2","name":"wait","arguments":"{\"cell_id\":\"7\",\"max_tokens\":100}"}}"#;
        assert_eq!(kinds(parse_codex_line(exec)), [tool("exec", "cargo test second line", None)]);
        assert_eq!(kinds(parse_codex_line(func)), [tool("wait", r#"{"cell_id":"7","max_tokens":100}"#, None)]);
    }

    #[test]
    fn codex_applied_patches_report_the_files_they_changed() {
        let line = r#"{"type":"event_msg","payload":{"type":"patch_apply_end","success":true,"changes":{"/repo/src/a.rs":{"type":"update","unified_diff":"..."},"/repo/src/b.rs":{"type":"add"}}}}"#;
        assert_eq!(
            kinds(parse_codex_line(line)),
            [
                tool("apply_patch", "/repo/src/a.rs", Some("/repo/src/a.rs")),
                tool("apply_patch", "/repo/src/b.rs", Some("/repo/src/b.rs"))
            ]
        );
        let failed = line.replace(r#""success":true"#, r#""success":false"#);
        assert_eq!(parse_codex_line(&failed), [], "a patch that did not apply changed nothing");
    }

    #[test]
    fn codex_tool_output_reasoning_and_broken_lines_are_ignored() {
        for line in [
            r#"{"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"c1","output":"SECRET=abc"}}"#,
            r#"{"type":"response_item","payload":{"type":"reasoning","encrypted_content":"x"}}"#,
            r#"{"type":"event_msg","payload":{"type":"token_count","info":null}}"#,
            "not json",
        ] {
            assert_eq!(parse_codex_line(line), [], "{line}");
        }
    }

    #[test]
    fn codex_first_line_tells_where_and_when_the_session_began() {
        let line = r#"{"timestamp":"2026-12-02T19:53:00Z","type":"session_meta","payload":{"id":"abc","cwd":"/repo","timestamp":"2026-12-02T19:52:58Z"}}"#;
        assert_eq!(codex_session_start(line), Some((PathBuf::from("/repo"), "2026-12-02T19:52:58Z".to_string())));
        assert_eq!(codex_session_start(r#"{"type":"event_msg","payload":{}}"#), None);
    }

    // ---- subscription signals --------------------------------------------

    #[test]
    fn claude_rate_limit_record_gives_the_reset_time() {
        let line = r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","apiErrorStatus":429,"apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1794988800,"rateLimitType":"seven_day"}},"quotaLimits":{"status":"rejected","resetsAt":1794988800},"message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your weekly limit · resets Mon 12:00am"}]}}"#;
        assert_eq!(
            claude_signal(line, "claude"),
            Some(Signal::LimitHit {
                agent: "claude".into(),
                resets_at: Some(1794988800),
                what: "You've hit your weekly limit · resets Mon 12:00am".into()
            })
        );
    }

    #[test]
    fn claude_login_failure_asks_for_a_login() {
        let line = r#"{"type":"assistant","isApiErrorMessage":true,"error":"authentication_failed","message":{"model":"<synthetic>","content":[{"type":"text","text":"Login expired · Please run /login"}]}}"#;
        assert_eq!(claude_signal(line, "claude"), Some(Signal::LoginNeeded { agent: "claude".into() }));
    }

    #[test]
    fn claude_other_errors_say_nothing_about_the_subscription() {
        let line = r#"{"type":"assistant","isApiErrorMessage":true,"error":"server_error","message":{"model":"<synthetic>","content":[{"type":"text","text":"API Error: overloaded"}]}}"#;
        assert_eq!(claude_signal(line, "claude"), None);
    }

    #[test]
    fn a_claude_reply_means_the_subscription_works() {
        let reply =
            r#"{"type":"assistant","message":{"model":"claude-haiku-5-5","content":[{"type":"text","text":"Done."}]}}"#;
        assert_eq!(claude_signal(reply, "claude"), Some(Signal::Working { agent: "claude".into() }));
        let subagent = r#"{"type":"assistant","isSidechain":true,"message":{"model":"claude-haiku-5-5","content":[{"type":"text","text":"x"}]}}"#;
        assert_eq!(claude_signal(subagent, "claude"), None);
        let typed = r#"{"type":"user","message":{"content":"hello"}}"#;
        assert_eq!(claude_signal(typed, "claude"), None);
    }

    #[test]
    fn codex_logs_how_full_its_windows_are() {
        let line = r#"{"type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":91.0,"window_minutes":300,"resets_at":1795983217},"secondary":{"used_percent":15.0,"window_minutes":10080,"resets_at":1796483661},"credits":null}}}"#;
        assert_eq!(
            codex_signal(line, "codex"),
            Some(Signal::Usage {
                agent: "codex".into(),
                windows: vec![
                    Window { minutes: 300, used_percent: 91.0, resets_at: 1795983217 },
                    Window { minutes: 10080, used_percent: 15.0, resets_at: 1796483661 },
                ],
            })
        );
    }

    #[test]
    fn codex_usage_without_any_window_is_ignored() {
        let line = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"premium","primary":null,"secondary":null}}}"#;
        assert_eq!(codex_signal(line, "codex"), None);
        let none = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":null}}"#;
        assert_eq!(codex_signal(none, "codex"), None);
    }

    #[test]
    fn codex_usage_limit_error_is_a_limit_hit() {
        for kind in ["task_complete", "turn_aborted"] {
            let line = format!(
                r#"{{"type":"event_msg","payload":{{"type":"{kind}","error":{{"message":"You've reached your usage limit.","codex_error_info":"usage_limit_exceeded"}}}}}}"#
            );
            assert_eq!(
                codex_signal(&line, "codex"),
                Some(Signal::LimitHit {
                    agent: "codex".into(),
                    resets_at: None,
                    what: "You've reached your usage limit.".into()
                }),
                "{kind}"
            );
        }
        let other = r#"{"type":"event_msg","payload":{"type":"task_complete","error":{"message":"busy","codex_error_info":"server_overloaded"}}}"#;
        assert_eq!(codex_signal(other, "codex"), None);
    }

    #[test]
    fn a_codex_reply_means_the_subscription_works() {
        let new = r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"type":"Text","text":"ok"}]}}}"#;
        let old = r#"{"type":"event_msg","payload":{"type":"agent_message","message":"ok"}}"#;
        assert_eq!(codex_signal(new, "codex"), Some(Signal::Working { agent: "codex".into() }));
        assert_eq!(codex_signal(old, "codex"), Some(Signal::Working { agent: "codex".into() }));
        let done = r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"ok"}}"#;
        assert_eq!(codex_signal(done, "codex"), None);
    }

    #[test]
    fn claude_status_line_data_gives_both_windows() {
        // the shape documented at code.claude.com/docs/en/statusline
        let json = r#"{"model":{"id":"claude-haiku-5-5"},"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},"seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#;
        assert_eq!(
            claude_usage(json, "claude"),
            Some(Signal::Usage {
                agent: "claude".into(),
                windows: vec![
                    Window { minutes: 300, used_percent: 23.5, resets_at: 1738425600 },
                    Window { minutes: 10080, used_percent: 41.2, resets_at: 1738857600 },
                ],
            })
        );
    }

    #[test]
    fn claude_status_line_data_without_limits_says_nothing() {
        // before the first reply of a session, and for accounts without a plan
        assert_eq!(claude_usage(r#"{"model":{"id":"x"}}"#, "claude"), None);
        assert_eq!(claude_usage(r#"{"rate_limits":{}}"#, "claude"), None);
        assert_eq!(claude_usage("not json", "claude"), None);
        let only_week = r#"{"rate_limits":{"seven_day":{"used_percentage":5,"resets_at":1738857600}}}"#;
        assert!(matches!(claude_usage(only_week, "claude"), Some(Signal::Usage { windows, .. }) if windows.len() == 1));
    }

    #[test]
    fn agy_usage_is_split_by_family_of_models() {
        // the shape `agy usage --json` printed on 2026-12-02 (agy 1.5.22)
        let out = r#"{"status":"SUCCESS","response":"...","command":{"name":"usage","data":{"groups":[
            {"name":"Gemini Models","buckets":[
                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0,"reset_time":"2026-12-08T10:04:46Z"},
                {"id":"gemini-5h","window":"5h","disabled":true,"remaining_fraction":1}]},
            {"name":"Claude and GPT models","buckets":[
                {"id":"3p-weekly","window":"weekly","remaining_fraction":0.7422658205032349,"reset_time":"2026-12-09T18:48:50Z"},
                {"id":"3p-5h","window":"5h","remaining_fraction":0.4845316708087921,"reset_time":"2026-12-02T23:48:50Z"}]}]}}}"#;
        let signals = agy_usage(out, "agy");
        let find = |name: &str| {
            signals.iter().find_map(|s| match s {
                Signal::Usage { agent, windows } if agent == name => Some(windows.clone()),
                _ => None,
            })
        };
        let gemini = find("agy:gemini").expect("gemini family");
        assert_eq!(gemini.len(), 1, "a switched-off window is not a limit");
        assert_eq!((gemini[0].minutes, gemini[0].used_percent), (10080, 100.0));
        assert_eq!(gemini[0].resets_at, 1_796_724_286);

        let claude = find("agy:claude").expect("claude family");
        assert_eq!(claude.len(), 2);
        assert!((claude[0].used_percent - 25.77).abs() < 0.01, "{claude:?}");
        assert_eq!(claude[1].minutes, 300);
        assert!((claude[1].used_percent - 51.55).abs() < 0.01, "{claude:?}");
        assert_eq!(find("agy:gpt"), find("agy:claude"), "one group, two families of names");
        assert_eq!(signals.len(), 3);
    }

    #[test]
    fn agy_usage_that_cannot_be_read_gives_nothing() {
        assert_eq!(agy_usage("Please sign in", "agy"), []);
        assert_eq!(agy_usage(r#"{"status":"ERROR"}"#, "agy"), []);
    }

    // ---- writing ---------------------------------------------------------

    #[test]
    fn turns_are_written_as_readable_markdown() {
        let at = "2026-12-02T19:52:01.000Z".to_string();
        assert_eq!(
            render_turn("claude", &Turn { at: at.clone(), kind: user("add rate\nlimiting") }),
            "\n**You** to claude · 2026-12-02 19:52 UTC\n\nadd rate\nlimiting\n"
        );
        assert_eq!(
            render_turn("codex", &Turn { at: at.clone(), kind: assistant("Done.") }),
            "\n**codex** · 2026-12-02 19:52 UTC\n\nDone.\n"
        );
        assert_eq!(
            render_turn("codex", &Turn { at, kind: tool("exec", "cargo test", None) }),
            "- codex ran exec: `cargo test`\n"
        );
    }

    #[test]
    fn a_turn_without_a_timestamp_still_renders() {
        assert_eq!(render_turn("agy", &Turn { at: String::new(), kind: assistant("ok") }), "\n**agy**\n\nok\n");
    }

    fn sample_turns() -> Vec<(String, Turn)> {
        let t = |agent: &str, at: &str, kind: TurnKind| (agent.to_string(), Turn { at: at.into(), kind });
        vec![
            t("claude", "2026-12-02T19:00:00Z", user("set up the project")),
            t("claude", "2026-12-02T19:01:00Z", tool("Write", "/repo/Cargo.toml", Some("/repo/Cargo.toml"))),
            t("claude", "2026-12-02T19:02:00Z", assistant("Project is set up.")),
            t("codex", "2026-12-02T19:10:00Z", user("add rate limiting to /login")),
            t("codex", "2026-12-02T19:11:00Z", tool("exec", "cargo test", None)),
            t("codex", "2026-12-02T19:12:00Z", tool("apply_patch", "/repo/src/limit.rs", Some("/repo/src/limit.rs"))),
            t("codex", "2026-12-02T19:13:00Z", assistant("Limiter added, 429 tests remain.")),
        ]
    }

    #[test]
    fn state_leads_with_the_latest_request_and_the_last_reply() {
        let state = build_state(Path::new("/repo"), &sample_turns(), "");
        let latest = state.find("## Latest request").unwrap();
        let reply = state.find("## Last reply").unwrap();
        assert!(state[latest..reply].contains("add rate limiting to /login"), "{state}");
        assert!(state[latest..reply].contains("codex"), "{state}");
        assert!(state[reply..].contains("Limiter added, 429 tests remain."), "{state}");
        assert!(state.starts_with("# Where this work stands\n"), "{state}");
        assert!(state.contains("/repo"), "{state}");
    }

    #[test]
    fn state_lists_earlier_requests_files_changed_and_commands_newest_first() {
        let state = build_state(Path::new("/repo"), &sample_turns(), "");
        let earlier = &state[state.find("## Earlier requests").unwrap()..];
        assert!(earlier.contains("set up the project"), "{state}");
        let files = &state[state.find("## Files changed").unwrap()..];
        assert!(files.find("src/limit.rs").unwrap() < files.find("Cargo.toml").unwrap(), "{state}");
        assert!(files.contains("- src/limit.rs (codex)"), "paths inside the project are shown relative: {state}");
        let commands = &state[state.find("## Commands run").unwrap()..];
        assert!(commands.contains("`cargo test`"), "{state}");
        assert!(!commands.contains("Cargo.toml"), "file edits are not commands: {state}");
    }

    #[test]
    fn state_keeps_notes_written_below_the_marker() {
        let first = build_state(Path::new("/repo"), &sample_turns(), "");
        assert!(first.trim_end().ends_with(NOTES_MARKER), "{first}");
        let with_notes = format!("{first}\nDecision: token bucket, not sliding window.\n");
        let second = build_state(Path::new("/repo"), &sample_turns()[..3], &with_notes);
        assert!(second.ends_with("\nDecision: token bucket, not sliding window.\n"), "{second}");
        assert_eq!(second.matches(NOTES_MARKER).count(), 1);
        assert!(!second.contains("add rate limiting"), "the part above the marker is rebuilt: {second}");
    }

    #[test]
    fn state_with_no_conversation_yet_says_so() {
        let state = build_state(Path::new("/repo"), &[], "");
        assert!(state.contains("Nothing has been asked yet."), "{state}");
    }

    #[test]
    fn tail_returns_only_finished_lines_and_only_once() {
        let dir = TestDir::new("tail");
        let path = dir.path().join("log.jsonl");
        let mut file = std::fs::File::create(&path).unwrap();
        let mut tail = Tail::new(path.clone());
        file.write_all(b"one\ntwo\nthr").unwrap();
        assert_eq!(tail.read_new_lines().unwrap(), ["one", "two"]);
        assert_eq!(tail.read_new_lines().unwrap(), Vec::<String>::new());
        file.write_all(b"ee\n").unwrap();
        assert_eq!(tail.read_new_lines().unwrap(), ["three"]);
    }

    #[test]
    fn tail_of_a_file_that_does_not_exist_yet_is_empty() {
        let dir = TestDir::new("tail");
        let mut tail = Tail::new(dir.path().join("later.jsonl"));
        assert_eq!(tail.read_new_lines().unwrap(), Vec::<String>::new());
    }

    #[test]
    fn tail_starts_over_when_the_file_was_replaced_by_a_shorter_one() {
        let dir = TestDir::new("tail");
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, "a long first line\n").unwrap();
        let mut tail = Tail::new(path.clone());
        tail.read_new_lines().unwrap();
        std::fs::write(&path, "new\n").unwrap();
        assert_eq!(tail.read_new_lines().unwrap(), ["new"]);
    }

    #[test]
    fn session_ids_are_valid_random_uuids() {
        let a = new_session_id().unwrap();
        let b = new_session_id().unwrap();
        assert_ne!(a, b);
        let parts: Vec<&str> = a.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), [8, 4, 4, 4, 12]);
        assert!(a.chars().all(|c| c == '-' || c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert!(parts[2].starts_with('4'), "version 4: {a}");
        assert!(matches!(parts[3].chars().next(), Some('8' | '9' | 'a' | 'b')), "variant: {a}");
    }
}
