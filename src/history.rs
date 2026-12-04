//! Messages typed into the prompt bar earlier, for the up and down arrows.
//!
//! They are kept per project next to the shared transcript, one message
//! per line, so the arrows also bring back what was typed yesterday. A
//! message sent again moves to the end: each is kept once.

use std::io::Write;
use std::path::PathBuf;

/// The most messages kept.
const KEEP: usize = 500;

#[derive(Debug, Default)]
pub struct History {
    /// Oldest first.
    entries: Vec<String>,
    /// The entry on show while the arrows are in use.
    at: Option<usize>,
    /// What was in the bar when the first arrow was pressed. It comes back
    /// when the down arrow goes past the newest entry.
    draft: String,
    file: Option<PathBuf>,
}

/// One message as one line: a line break is written as `\n` and a
/// backslash as `\\`.
fn encode(message: &str) -> String {
    message.replace('\\', "\\\\").replace('\n', "\\n")
}

fn decode(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, chars.clone().next()) {
            ('\\', Some('n')) => {
                chars.next();
                out.push('\n');
            }
            ('\\', Some('\\')) => {
                chars.next();
                out.push('\\');
            }
            _ => out.push(c),
        }
    }
    out
}

impl History {
    /// Reads the history kept in `file`. With no file the history lives
    /// only as long as alb runs.
    pub fn load(file: Option<PathBuf>) -> History {
        let lines: Vec<String> = file
            .as_deref()
            .and_then(|file| std::fs::read_to_string(file).ok())
            .map(|text| text.lines().filter(|line| !line.is_empty()).map(decode).collect())
            .unwrap_or_default();
        let read = lines.len();
        // The file is only ever added to, so a message sent twice is in it
        // twice. The later one counts.
        let mut entries: Vec<String> = Vec::new();
        for line in lines {
            entries.retain(|entry| *entry != line);
            entries.push(line);
        }
        if entries.len() > KEEP {
            entries.drain(..entries.len() - KEEP);
        }
        if read > KEEP {
            // The file had grown past what is kept: write it out short again.
            if let Some(file) = &file {
                let text: String = entries.iter().map(|entry| encode(entry) + "\n").collect();
                let _ = std::fs::write(file, text);
            }
        }
        History { entries, at: None, draft: String::new(), file }
    }

    /// Remembers a message that was sent. One that was sent before moves
    /// to the end, so each is kept once.
    pub fn push(&mut self, message: &str) {
        self.stop();
        let message = message.trim();
        if message.is_empty() || self.entries.last().is_some_and(|last| last == message) {
            return;
        }
        self.entries.retain(|entry| entry != message);
        self.entries.push(message.to_string());
        if self.entries.len() > KEEP {
            self.entries.remove(0);
        }
        if let Some(file) = &self.file {
            // A history that cannot be saved still works until alb closes.
            let opened = std::fs::OpenOptions::new().create(true).append(true).open(file);
            if let Ok(mut opened) = opened {
                let _ = writeln!(opened, "{}", encode(message));
            }
        }
    }

    /// True while the arrows are showing an earlier message.
    pub fn browsing(&self) -> bool {
        self.at.is_some()
    }

    /// The message before the one on show. `draft` is what the bar holds
    /// now; it is kept for the way back when the arrows have just started.
    pub fn older(&mut self, draft: &str) -> Option<&str> {
        let next = match self.at {
            None => self.entries.len().checked_sub(1)?,
            Some(at) => at.checked_sub(1)?,
        };
        if self.at.is_none() {
            self.draft = draft.to_string();
        }
        self.at = Some(next);
        self.entries.get(next).map(String::as_str)
    }

    /// The message after the one on show, or what was being typed when
    /// there is none newer. `None` when the arrows are not in use.
    pub fn newer(&mut self) -> Option<String> {
        let at = self.at?;
        if at + 1 < self.entries.len() {
            self.at = Some(at + 1);
            self.entries.get(at + 1).cloned()
        } else {
            self.at = None;
            Some(std::mem::take(&mut self.draft))
        }
    }

    /// The message on show was edited or sent: the arrows start from the
    /// newest again.
    pub fn stop(&mut self) {
        self.at = None;
        self.draft.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testdir::TestDir;

    fn with(messages: &[&str]) -> History {
        let mut history = History::default();
        for message in messages {
            history.push(message);
        }
        history
    }

    #[test]
    fn up_walks_back_through_what_was_sent_and_stops_at_the_oldest() {
        let mut history = with(&["first", "second", "third"]);
        assert_eq!(history.older(""), Some("third"));
        assert_eq!(history.older(""), Some("second"));
        assert_eq!(history.older(""), Some("first"));
        assert_eq!(history.older(""), None, "nothing older than the first");
        assert!(history.browsing());
    }

    #[test]
    fn down_comes_back_and_ends_with_what_was_being_typed() {
        let mut history = with(&["first", "second"]);
        history.older("half a thought");
        history.older("half a thought");
        assert_eq!(history.newer().as_deref(), Some("second"));
        assert_eq!(history.newer().as_deref(), Some("half a thought"));
        assert!(!history.browsing());
        assert_eq!(history.newer(), None, "down does nothing when the arrows are not in use");
    }

    #[test]
    fn nothing_sent_yet_means_nothing_to_show() {
        let mut history = History::default();
        assert_eq!(history.older("draft"), None);
        assert!(!history.browsing());
    }

    #[test]
    fn a_repeat_and_an_empty_message_are_not_kept() {
        let mut history = with(&["run the tests", "run the tests", "  ", "run the tests  "]);
        assert_eq!(history.older(""), Some("run the tests"));
        assert_eq!(history.older(""), None);
    }

    #[test]
    fn a_message_sent_again_moves_to_the_end_and_is_kept_once() {
        let mut history = with(&["run the tests", "fix the build", "run the tests"]);
        assert_eq!(history.older(""), Some("run the tests"));
        assert_eq!(history.older(""), Some("fix the build"));
        assert_eq!(history.older(""), None, "the first copy is gone");
    }

    #[test]
    fn a_file_with_repeats_is_read_as_one_of_each_and_written_out_short() {
        let dir = TestDir::new("history");
        let file = dir.path().join("history");
        let lines: String = (0..KEEP + 10).map(|n| if n % 2 == 0 { "even\n" } else { "odd\n" }).collect();
        std::fs::write(&file, lines).unwrap();
        let mut history = History::load(Some(file.clone()));
        assert_eq!(history.older(""), Some("odd"));
        assert_eq!(history.older(""), Some("even"));
        assert_eq!(history.older(""), None);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "even\nodd\n", "the file does not grow without end");
    }

    #[test]
    fn sending_a_message_ends_the_walk() {
        let mut history = with(&["first", "second"]);
        history.older("");
        history.older("");
        history.push("third");
        assert!(!history.browsing());
        assert_eq!(history.older(""), Some("third"));
    }

    #[test]
    fn messages_survive_a_restart_with_their_line_breaks() {
        let dir = TestDir::new("history");
        let file = dir.path().join("history");
        let mut history = History::load(Some(file.clone()));
        history.push("fix the test");
        history.push("two\nlines with a \\ and a literal \\n");

        let mut again = History::load(Some(file));
        assert_eq!(again.older(""), Some("two\nlines with a \\ and a literal \\n"));
        assert_eq!(again.older(""), Some("fix the test"));
    }

    #[test]
    fn only_the_newest_messages_are_kept() {
        let dir = TestDir::new("history");
        let file = dir.path().join("history");
        let lines: String = (0..KEEP + 40).map(|n| format!("message {n}\n")).collect();
        std::fs::write(&file, lines).unwrap();
        let mut history = History::load(Some(file.clone()));
        assert_eq!(history.older(""), Some(format!("message {}", KEEP + 39).as_str()));
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), KEEP, "the file is cut down too");
        for n in 0..10 {
            history.push(&format!("more {n}"));
        }
        assert_eq!(history.entries.len(), KEEP);
    }

    #[test]
    fn a_history_with_no_file_works_while_alb_runs() {
        let mut history = History::load(None);
        history.push("hello");
        assert_eq!(history.older(""), Some("hello"));
    }
}
