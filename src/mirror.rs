//! Keeps `transcript.md` and `state.md` up to date while agents work, by
//! following the session logs the CLIs write themselves.

use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::app::SessionWatch;
use crate::config::{AgentKind, AgentSpec};
use crate::quota::Signal;
pub use crate::transcript::parse_utc;
use crate::transcript::{
    Tail, Turn, TurnKind, agy_request, agy_signal, build_brief, build_state, claude_signal, claude_usage,
    codex_session_start, codex_signal, new_session_id, parse_agy_line, parse_claude_line, parse_codex_line,
    render_turn,
};
use crate::workspace::slug;

/// Folders the mirror reads from and writes to.
#[derive(Clone, Debug)]
pub struct MirrorPaths {
    /// Where `transcript.md` and `state.md` go.
    pub data_dir: PathBuf,
    /// The folder the agents run in.
    pub project: PathBuf,
    /// `~/.claude/projects`
    pub claude_projects: PathBuf,
    /// `~/.codex/sessions`
    pub codex_sessions: PathBuf,
    /// `~/.gemini/antigravity-cli`
    pub agy_home: PathBuf,
    /// Set when Claude Code may be given alb's status line helper.
    pub usage_capture: Option<UsageCapture>,
}

/// How Claude Code's own usage figures reach alb. Claude Code hands them to
/// whatever command is set as its status line; alb names itself as that
/// command, for the sessions it starts, and writes the figures to a file.
#[derive(Clone, Debug)]
pub struct UsageCapture {
    /// The alb program itself, run as `alb __statusline <file>`.
    pub helper: PathBuf,
    pub file: PathBuf,
}

/// A path as one word for a shell, whatever characters it holds.
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// How to find the log of one agent run.
#[derive(Clone, Debug)]
pub enum Source {
    /// Claude Code was started with `--session-id`, so its file name is known.
    Claude { session_id: String },
    /// Codex picks its own id. Its log is the one that began in this project
    /// at or after this moment.
    Codex { started: SystemTime },
    /// agy picks its own id too, and its readable transcript does not say
    /// which folder it belongs to. Its prompt history does: the transcript
    /// is the one that begins with something typed in this project at or
    /// after this moment.
    Agy { started: SystemTime },
}

/// Something typed into agy in this project that no conversation has been
/// matched to yet.
struct Typed {
    /// As typed, with every run of white space as one space.
    text: String,
    /// How many more rounds to look for a conversation that begins with it.
    /// A message that carries a conversation on never finds one.
    rounds: u8,
}

/// White space written one way, so the same text compares equal wherever
/// it was copied from.
fn squeezed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

const TRANSCRIPT_HEADER: &str = "# Conversation in this project\n\n\
Kept by alb from the agents' own session logs, oldest first. What tools printed is left out.\n";
/// Turns kept in memory for rebuilding `state.md`.
const RECENT_TURNS: usize = 400;

struct Tracked {
    agent: String,
    source: Source,
    /// Set once the log file has been found.
    tail: Option<Tail>,
    /// The "new session" heading has been written to the transcript.
    announced: bool,
    /// The last thing said in this log, to drop an immediate repeat: some
    /// codex versions log every message in two forms.
    last_said: Option<TurnKind>,
    /// "It works" has been reported since the session began or since the
    /// last sign of trouble, so it need not be said again for every reply.
    said_working: bool,
    /// agy only: its prompt history, read as it grows.
    history: Option<Tail>,
    /// agy only: what the history shows was typed here and is not yet
    /// matched to a conversation.
    typed: Vec<Typed>,
}

/// The part that does the work, one step at a time. `Mirror` runs it on a
/// thread; tests call it directly.
pub struct Worker {
    paths: MirrorPaths,
    tracked: Vec<Tracked>,
    /// Log files already matched to an agent run.
    bound: Vec<PathBuf>,
    recent: VecDeque<(String, Turn)>,
    /// What the logs said about the subscriptions, not yet handed out.
    signals: Vec<Signal>,
    /// Usage files to watch: the agent, the file, and what it last held.
    usage_files: Vec<(String, PathBuf, String)>,
    /// The codex agents whose usage is looked up, whether or not one of
    /// their sessions is followed yet.
    codex_agents: Vec<String>,
    /// When codex's logs were last searched for a newer usage report.
    usage_looked: Option<Instant>,
    /// The time written on the newest codex usage report handed out.
    codex_usage_at: String,
}

/// How long codex's usage figures may go without a look at its other
/// sessions, and how many of its newest logs are opened for that.
const CODEX_USAGE_EVERY: Duration = Duration::from_secs(30);
const CODEX_LOGS_OPENED: usize = 3;
/// How much of the end of a log is read for it. One real log was 81 MB.
const LOG_END_BYTES: u64 = 256 * 1024;

/// The time written on a line of a codex log, or nothing.
fn line_time(line: &str) -> String {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|record| record["timestamp"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The last usage report in a codex log, as the line it is on and the time
/// written on it.
fn last_usage_report(path: &Path) -> Option<(String, String)> {
    let mut file = std::fs::File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(LOG_END_BYTES))).ok()?;
    let mut end = Vec::new();
    file.read_to_end(&mut end).ok()?;
    // A first line cut in two is not a record and is passed over.
    String::from_utf8_lossy(&end).lines().rev().filter(|line| line.contains("token_count")).find_map(|line| {
        let at = line_time(line);
        let reports = matches!(codex_signal(line, ""), Some(Signal::Usage { .. }));
        (reports && !at.is_empty()).then(|| (at, line.to_string()))
    })
}

impl Worker {
    pub fn new(paths: MirrorPaths) -> Worker {
        Worker {
            paths,
            tracked: Vec::new(),
            bound: Vec::new(),
            recent: VecDeque::new(),
            signals: Vec::new(),
            usage_files: Vec::new(),
            codex_agents: Vec::new(),
            usage_looked: None,
            codex_usage_at: String::new(),
        }
    }

    /// Has the usage of a codex agent looked up from now on, starting with
    /// the next round. Its figures are wanted for the first choice of the
    /// day, which is made before its tab has ever been opened.
    pub fn watch_codex_usage(&mut self, agent: &str) {
        if !self.codex_agents.iter().any(|name| name == agent) {
            self.codex_agents.push(agent.to_string());
            self.usage_looked = None;
            // A report already handed out was not for this agent.
            self.codex_usage_at.clear();
        }
    }

    /// Looks for a usage report newer than the last one handed out, in any
    /// of codex's sessions. The limits are the account's, whichever window
    /// or folder the work was done in, and a session alb did not start is
    /// as good a witness as one it did. Only the figures are taken.
    pub fn refresh_codex_usage(&mut self) {
        self.usage_looked = Some(Instant::now());
        let agents = &self.codex_agents;
        if agents.is_empty() {
            return;
        }
        let mut logs = Vec::new();
        collect_logs(&self.paths.codex_sessions, 4, &mut logs);
        let mut by_age: Vec<(SystemTime, PathBuf)> =
            logs.into_iter().filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path))).collect();
        by_age.sort();
        let newest = by_age
            .iter()
            .rev()
            .take(CODEX_LOGS_OPENED)
            .filter_map(|(_, path)| last_usage_report(path))
            .max_by(|a, b| a.0.cmp(&b.0));
        let Some((at, line)) = newest.filter(|(at, _)| *at > self.codex_usage_at) else { return };
        let news: Vec<Signal> = agents.iter().filter_map(|agent| codex_signal(&line, agent)).collect();
        self.signals.extend(news);
        self.codex_usage_at = at;
    }

    pub fn track(&mut self, agent: &str, source: Source) {
        if matches!(source, Source::Codex { .. }) {
            self.watch_codex_usage(agent);
        }
        self.tracked.push(Tracked {
            agent: agent.to_string(),
            source,
            tail: None,
            announced: false,
            last_said: None,
            said_working: false,
            history: None,
            typed: Vec::new(),
        });
    }

    /// What `reader` has to be told to carry on a conversation the other
    /// agents held, with where the whole of it is. `None` when it has seen
    /// everything.
    pub fn brief(&self, reader: &str) -> Option<String> {
        let turns: Vec<(String, Turn)> = self.recent.iter().cloned().collect();
        let said = build_brief(&self.paths.project, &turns, reader)?;
        // The agents run in the project folder: a path from there is enough
        // when the record is kept inside it.
        let record = self.paths.data_dir.join("transcript.md");
        let record = record.strip_prefix(&self.paths.project).unwrap_or(&record);
        Some(format!("{said}\n\nThe whole record is in {}.", record.display()))
    }

    /// Reports the usage figures in `file` whenever its contents change.
    pub fn watch_usage(&mut self, agent: &str, file: PathBuf) {
        if !self.usage_files.iter().any(|(name, path, _)| name == agent && *path == file) {
            self.usage_files.push((agent.to_string(), file, String::new()));
        }
    }

    /// Limit, login and usage news found in the logs since the last call.
    pub fn take_signals(&mut self) -> Vec<Signal> {
        std::mem::take(&mut self.signals)
    }

    /// Copies whatever the agents logged since the last call. Returns how
    /// many new turns were written.
    pub fn poll(&mut self) -> io::Result<usize> {
        if self.usage_looked.is_none_or(|at| at.elapsed() >= CODEX_USAGE_EVERY) {
            self.refresh_codex_usage();
        }
        for (agent, file, last) in &mut self.usage_files {
            let Ok(now) = std::fs::read_to_string(&*file) else { continue };
            if now != *last {
                self.signals.extend(claude_usage(&now, agent));
                *last = now;
            }
        }

        let mut text = String::new();
        let mut count = 0;

        for index in 0..self.tracked.len() {
            if let Source::Agy { started } = self.tracked[index].source {
                self.follow_agy(index, started);
            } else if self.tracked[index].tail.is_none() {
                let Some(path) = self.locate(&self.tracked[index].source) else { continue };
                self.bound.push(path.clone());
                self.tracked[index].tail = Some(Tail::new(path));
            }
            let tracked = &mut self.tracked[index];
            let Some(tail) = &mut tracked.tail else { continue };
            for line in tail.read_new_lines()? {
                let signal = match tracked.source {
                    Source::Claude { .. } => claude_signal(&line, &tracked.agent),
                    Source::Codex { .. } => codex_signal(&line, &tracked.agent),
                    // agy says nothing about limits here; alb reads those
                    // off its screen. A reply says it is at work.
                    Source::Agy { .. } => agy_signal(&line, &tracked.agent),
                };
                // A usage report no newer than one already handed out, from
                // this session or another, says nothing new.
                let signal = signal.filter(|signal| {
                    let at = if matches!(signal, Signal::Usage { .. }) { line_time(&line) } else { String::new() };
                    if at.is_empty() {
                        return true;
                    }
                    let news = at > self.codex_usage_at;
                    if news {
                        self.codex_usage_at = at;
                    }
                    news
                });
                match signal {
                    // Said already for this session; every reply would repeat it.
                    Some(Signal::Working { .. }) if tracked.said_working => {}
                    Some(signal) => {
                        match signal {
                            Signal::Working { .. } => tracked.said_working = true,
                            Signal::LimitHit { .. } | Signal::LoginNeeded { .. } => tracked.said_working = false,
                            Signal::Usage { .. } => {}
                        }
                        self.signals.push(signal);
                    }
                    None => {}
                }
                let turns = match tracked.source {
                    Source::Claude { .. } => parse_claude_line(&line),
                    Source::Codex { .. } => parse_codex_line(&line),
                    Source::Agy { .. } => parse_agy_line(&line),
                };
                // A refusal by agy is read off its screen and never passes
                // here, so every request it answers says anew that it works.
                if matches!(tracked.source, Source::Agy { .. })
                    && turns.iter().any(|turn| matches!(turn.kind, TurnKind::User(_)))
                {
                    tracked.said_working = false;
                }
                for turn in turns {
                    if matches!(turn.kind, TurnKind::User(_) | TurnKind::Assistant(_)) {
                        let repeats = tracked.last_said.as_ref() == Some(&turn.kind);
                        if repeats && matches!(tracked.source, Source::Codex { .. }) {
                            continue;
                        }
                        tracked.last_said = Some(turn.kind.clone());
                    }
                    if !tracked.announced {
                        text.push_str(&format!("\n## {} session\n", tracked.agent));
                        tracked.announced = true;
                    }
                    text.push_str(&render_turn(&tracked.agent, &turn));
                    self.recent.push_back((tracked.agent.clone(), turn));
                    count += 1;
                }
            }
        }
        if count == 0 {
            return Ok(0);
        }
        while self.recent.len() > RECENT_TURNS {
            self.recent.pop_front();
        }

        std::fs::create_dir_all(&self.paths.data_dir)?;
        let mut transcript =
            std::fs::OpenOptions::new().create(true).append(true).open(self.paths.data_dir.join("transcript.md"))?;
        if transcript.metadata()?.len() == 0 {
            transcript.write_all(TRANSCRIPT_HEADER.as_bytes())?;
        }
        transcript.write_all(text.as_bytes())?;

        let state_path = self.paths.data_dir.join("state.md");
        let previous = std::fs::read_to_string(&state_path).unwrap_or_default();
        std::fs::write(state_path, build_state(&self.paths.project, self.recent.make_contiguous(), &previous))?;
        Ok(count)
    }

    /// Keeps an agy run pointed at the conversation it is in. agy's prompt
    /// history says what was typed in which folder; the conversation is the
    /// one whose transcript begins with that text. A conversation the user
    /// starts later in the same run is found the same way.
    fn follow_agy(&mut self, index: usize, started: SystemTime) {
        /// At one round a second, long enough for agy to create the file.
        const ROUNDS: u8 = 20;
        let Ok(since) = started.duration_since(SystemTime::UNIX_EPOCH) else { return };
        // Two seconds of slack for clock rounding.
        let since_ms = u64::try_from(since.as_millis()).unwrap_or(u64::MAX).saturating_sub(2000);

        let history = self.paths.agy_home.join("history.jsonl");
        let lines =
            self.tracked[index].history.get_or_insert_with(|| Tail::new(history)).read_new_lines().unwrap_or_default();
        let mut typed = std::mem::take(&mut self.tracked[index].typed);
        for line in lines {
            let Ok(entry) = serde_json::from_str::<Value>(&line) else { continue };
            let here = entry["workspace"].as_str().is_some_and(|folder| Path::new(folder) == self.paths.project);
            let in_this_run = entry["timestamp"].as_u64().is_some_and(|at| at >= since_ms);
            if let Some(text) = entry["display"].as_str().filter(|_| here && in_this_run) {
                typed.push(Typed { text: squeezed(text), rounds: ROUNDS });
            }
        }
        if let Some((which, path)) = self.agy_conversation(&typed, since.as_secs().saturating_sub(2)) {
            typed.remove(which);
            self.bound.push(path.clone());
            let tracked = &mut self.tracked[index];
            // A second conversation in one run gets a heading of its own.
            tracked.announced = false;
            tracked.last_said = None;
            tracked.tail = Some(Tail::new(path));
        }
        typed.retain_mut(|waiting| {
            waiting.rounds -= 1;
            waiting.rounds > 0
        });
        self.tracked[index].typed = typed;
    }

    /// The transcript of a conversation that began, since `since`, with one
    /// of the texts in `typed`, and which of them it was.
    fn agy_conversation(&self, typed: &[Typed], since: u64) -> Option<(usize, PathBuf)> {
        if typed.is_empty() {
            return None;
        }
        let since = SystemTime::UNIX_EPOCH + Duration::from_secs(since);
        let conversations = std::fs::read_dir(self.paths.agy_home.join("brain")).ok()?;
        conversations.flatten().find_map(|folder| {
            // A folder is made when its conversation begins, so the many
            // older ones are passed over without being opened.
            if folder.metadata().and_then(|meta| meta.modified()).is_ok_and(|made| made < since) {
                return None;
            }
            let path = folder.path().join(".system_generated").join("logs").join("transcript_full.jsonl");
            if self.bound.contains(&path) {
                return None;
            }
            let step = serde_json::from_str::<Value>(&first_line(&path)?).ok()?;
            let began_with = squeezed(agy_request(step["content"].as_str().filter(|_| step["type"] == "USER_INPUT")?));
            let which = typed.iter().position(|waiting| waiting.text == began_with)?;
            Some((which, path))
        })
    }

    /// Finds the log file for an agent run, if the CLI has created it yet.
    fn locate(&self, source: &Source) -> Option<PathBuf> {
        match source {
            Source::Claude { session_id } => claude_log(&self.paths.claude_projects, &self.paths.project, session_id),
            Source::Codex { started } => {
                let started = started.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
                let mut logs = Vec::new();
                collect_logs(&self.paths.codex_sessions, 4, &mut logs);
                logs.into_iter().find(|path| {
                    !self.bound.contains(path)
                        && first_line(path).and_then(|line| codex_session_start(&line)).is_some_and(|(cwd, began)| {
                            // Two seconds of slack for clock rounding.
                            cwd == self.paths.project && parse_utc(&began).is_some_and(|at| at + 2 >= started)
                        })
                })
            }
            // Found by `follow_agy`, which also has to keep looking.
            Source::Agy { .. } => None,
        }
    }
}

/// Every `.jsonl` file under `dir`, at most `depth` folders down.
fn collect_logs(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if depth > 0 {
                collect_logs(&path, depth - 1, found);
            }
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            found.push(path);
        }
    }
}

fn first_line(path: &Path) -> Option<String> {
    let mut line = String::new();
    io::BufReader::new(std::fs::File::open(path).ok()?).read_line(&mut line).ok()?;
    Some(line)
}

/// The log Claude Code keeps for a session, once it has created it. That
/// happens with the first message, not when the session starts.
fn claude_log(claude_projects: &Path, project: &Path, session_id: &str) -> Option<PathBuf> {
    let file = format!("{session_id}.jsonl");
    // Usually the folder named after the project; look in the others too
    // in case Claude Code changes how it names them.
    let expected = claude_projects.join(slug(project)).join(&file);
    if expected.is_file() {
        return Some(expected);
    }
    std::fs::read_dir(claude_projects)
        .ok()?
        .flatten()
        .map(|folder| folder.path().join(&file))
        .find(|path| path.is_file())
}

/// Runs a `Worker` in the background for the life of the app.
pub struct Mirror {
    /// Shared with the thread, so the app can ask for a brief at any moment.
    worker: Arc<Mutex<Worker>>,
    /// Wakes the thread before its time. Dropping it tells the thread to end.
    wake: Option<mpsc::Sender<()>>,
    usage_capture: Option<UsageCapture>,
    claude_projects: PathBuf,
    project: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Mirror {
    /// `on_signal` is called from the mirror's thread with limit, login and
    /// usage news read from the logs.
    pub fn start(paths: MirrorPaths, every: Duration, on_signal: impl Fn(Signal) + Send + 'static) -> Mirror {
        let usage_capture = paths.usage_capture.clone();
        let (claude_projects, project) = (paths.claude_projects.clone(), paths.project.clone());
        let worker = Arc::new(Mutex::new(Worker::new(paths)));
        let (wake, woken) = mpsc::channel::<()>();
        let shared = worker.clone();
        let thread = std::thread::spawn(move || {
            loop {
                // The app is closing when the other end is gone: copy what
                // is left, then stop.
                let closing = woken.recv_timeout(every) == Err(mpsc::RecvTimeoutError::Disconnected);
                let signals = {
                    let mut worker = shared.lock().unwrap_or_else(PoisonError::into_inner);
                    // A failed write (disk full, folder removed) is retried
                    // on the next round; there is nobody to report it to.
                    let _ = worker.poll();
                    worker.take_signals()
                };
                signals.into_iter().for_each(&on_signal);
                if closing {
                    return;
                }
            }
        });
        Mirror { worker, wake: Some(wake), usage_capture, claude_projects, project, thread: Some(thread) }
    }

    fn worker(&self) -> MutexGuard<'_, Worker> {
        self.worker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Has the thread look at the logs now rather than at its next round.
    fn wake(&self) {
        if let Some(wake) = &self.wake {
            let _ = wake.send(());
        }
    }

    fn follow(&self, agent: &str, source: Source) {
        self.worker().track(agent, source);
        self.wake();
    }

    /// Has the usage of a codex agent looked up from its own logs, from
    /// now on and before any session of it is started here.
    pub fn watch_codex_usage(&self, agent: &str) {
        self.worker().watch_codex_usage(agent);
        self.wake();
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        // Closing the channel tells the thread to do a last copy and end.
        self.wake = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl SessionWatch for Mirror {
    fn agent_starting(&self, spec: &AgentSpec, resume: Option<&str>) -> Vec<String> {
        match spec.kind() {
            AgentKind::Claude => {
                let mut args = Vec::new();
                // Claude Code lets the caller name a new session, so its log
                // file is known in advance and no other session in the same
                // folder can be mistaken for it. A resumed session keeps its
                // id and its file, which is already being followed.
                if resume.is_none()
                    && !claude_session_is_chosen_by_user(&spec.args)
                    && let Ok(session_id) = new_session_id()
                {
                    self.follow(&spec.name, Source::Claude { session_id: session_id.clone() });
                    args.extend(["--session-id".to_string(), session_id]);
                }
                // Usage figures: Claude Code passes them to its status line
                // command. Only when the user has no status line of their
                // own and passes no --settings themselves.
                if let Some(capture) = &self.usage_capture
                    && !spec.args.iter().any(|arg| arg == "--settings")
                {
                    self.worker().watch_usage(&spec.name, capture.file.clone());
                    self.wake();
                    let command =
                        format!("{} __statusline {}", shell_quote(&capture.helper), shell_quote(&capture.file));
                    let settings = serde_json::json!({ "statusLine": { "type": "command", "command": command } });
                    args.extend(["--settings".to_string(), settings.to_string()]);
                }
                args
            }
            AgentKind::Codex => {
                self.follow(&spec.name, Source::Codex { started: SystemTime::now() });
                Vec::new()
            }
            AgentKind::Agy => {
                self.follow(&spec.name, Source::Agy { started: SystemTime::now() });
                Vec::new()
            }
            // gemini's resume is by index. Not followed for now.
            _ => Vec::new(),
        }
    }

    fn brief(&self, reader: &str) -> Option<String> {
        let mut worker = self.worker();
        // The mirror looks at the logs once a second. A message sent right
        // after a reply must still carry that reply.
        let _ = worker.poll();
        worker.brief(reader)
    }

    fn has_conversation(&self, spec: &AgentSpec, session_id: &str) -> Option<bool> {
        match spec.kind() {
            AgentKind::Claude => Some(claude_log(&self.claude_projects, &self.project, session_id).is_some()),
            _ => None,
        }
    }
}

/// True when the user's own arguments already decide which Claude Code
/// session is used, so alb must not add `--session-id`.
pub fn claude_session_is_chosen_by_user(args: &[String]) -> bool {
    const FLAGS: [&str; 10] = [
        "--resume",
        "-r",
        "--continue",
        "-c",
        "--session-id",
        "--fork-session",
        "--from-pr",
        "--teleport",
        "--print",
        "-p",
    ];
    args.iter()
        .any(|arg| FLAGS.contains(&arg.as_str()) || arg.starts_with("--resume=") || arg.starts_with("--session-id="))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::Signal;
    use crate::workspace::testdir::TestDir;
    use std::fs;
    use std::io::Write;

    struct Rig {
        _dir: TestDir,
        paths: MirrorPaths,
        worker: Worker,
    }

    fn rig() -> Rig {
        let dir = TestDir::new("mirror");
        let paths = MirrorPaths {
            data_dir: dir.path().join("data"),
            project: dir.path().join("project"),
            claude_projects: dir.path().join("claude/projects"),
            codex_sessions: dir.path().join("codex/sessions"),
            agy_home: dir.path().join("agy"),
            usage_capture: None,
        };
        for folder in [&paths.data_dir, &paths.project, &paths.claude_projects, &paths.codex_sessions] {
            fs::create_dir_all(folder).unwrap();
        }
        Rig { worker: Worker::new(paths.clone()), paths, _dir: dir }
    }

    impl Rig {
        fn transcript(&self) -> String {
            fs::read_to_string(self.paths.data_dir.join("transcript.md")).unwrap_or_default()
        }
        fn state(&self) -> String {
            fs::read_to_string(self.paths.data_dir.join("state.md")).unwrap_or_default()
        }
        fn claude_log(&self, id: &str) -> PathBuf {
            let folder = self.paths.claude_projects.join("-any-project-name");
            fs::create_dir_all(&folder).unwrap();
            folder.join(format!("{id}.jsonl"))
        }
        fn codex_log(&self, name: &str, cwd: &Path, began: &str) -> PathBuf {
            let folder = self.paths.codex_sessions.join("2026/12/02");
            fs::create_dir_all(&folder).unwrap();
            let path = folder.join(format!("rollout-{name}.jsonl"));
            let meta = format!(
                r#"{{"timestamp":"{began}","type":"session_meta","payload":{{"id":"{name}","cwd":"{}","timestamp":"{began}"}}}}"#,
                cwd.display()
            );
            fs::write(&path, meta + "\n").unwrap();
            path
        }
    }

    impl Rig {
        /// The readable transcript agy keeps of one conversation.
        fn agy_log(&self, id: &str) -> PathBuf {
            let folder = self.paths.agy_home.join("brain").join(id).join(".system_generated/logs");
            fs::create_dir_all(&folder).unwrap();
            folder.join("transcript_full.jsonl")
        }
        /// Records that `text` was typed into agy in `workspace`, the way
        /// agy keeps its prompt history.
        fn agy_typed(&self, text: &str, workspace: &Path) {
            fs::create_dir_all(&self.paths.agy_home).unwrap();
            let line = serde_json::json!({"display": text, "timestamp": 1_796_400_000_000u64, "workspace": workspace});
            append(&self.paths.agy_home.join("history.jsonl"), &line.to_string());
        }
    }

    fn agy_asked(text: &str) -> String {
        let content = format!(
            "<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nlocal time\n</ADDITIONAL_METADATA>"
        );
        serde_json::json!({
            "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "created_at": "2026-12-04T16:59:10Z", "content": content
        })
        .to_string()
    }

    fn agy_replied(text: &str) -> String {
        serde_json::json!({
            "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-12-04T16:59:12Z", "content": text
        })
        .to_string()
    }

    fn append(path: &Path, line: &str) {
        let mut file = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        writeln!(file, "{line}").unwrap();
    }

    const CLAUDE_ASK: &str = r#"{"type":"user","timestamp":"2026-12-02T19:52:01Z","origin":{"kind":"human"},"message":{"content":"add rate limiting"}}"#;
    const CLAUDE_REPLY: &str = r#"{"type":"assistant","timestamp":"2026-12-02T19:52:09Z","message":{"content":[{"type":"text","text":"Limiter added."}]}}"#;
    const CODEX_ASK: &str = r#"{"timestamp":"2026-12-02T20:01:00Z","type":"event_msg","payload":{"type":"user_message","message":"now write the tests"}}"#;
    const CODEX_REPLY: &str = r#"{"timestamp":"2026-12-02T20:02:00Z","type":"event_msg","payload":{"type":"agent_message","message":"Tests written."}}"#;

    /// A moment in the far past, so every test log counts as "began after".
    fn long_ago() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
    }

    #[test]
    fn utc_timestamps_are_read_as_seconds_since_1970() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2001-09-09T01:46:40.000Z"), Some(1_000_000_000));
        assert_eq!(parse_utc("2026-12-02T19:52:58.123Z"), Some(1_796_241_178));
        assert_eq!(parse_utc("yesterday"), None);
        assert_eq!(parse_utc(""), None);
    }

    #[test]
    fn a_claude_session_is_copied_into_the_transcript_and_the_state() {
        let mut rig = rig();
        rig.worker.track("claude", Source::Claude { session_id: "abc-123".into() });
        let log = rig.claude_log("abc-123");
        append(&log, CLAUDE_ASK);
        append(&log, CLAUDE_REPLY);
        assert_eq!(rig.worker.poll().unwrap(), 2);

        let transcript = rig.transcript();
        assert!(transcript.starts_with("# Conversation in this project\n"), "{transcript}");
        assert!(transcript.contains("**You** to claude · 2026-12-02 19:52 UTC\n\nadd rate limiting\n"), "{transcript}");
        assert!(transcript.contains("**claude** · 2026-12-02 19:52 UTC\n\nLimiter added.\n"), "{transcript}");
        let state = rig.state();
        assert!(state.contains("add rate limiting") && state.contains("Limiter added."), "{state}");
    }

    #[test]
    fn nothing_is_written_twice_and_new_turns_are_appended() {
        let mut rig = rig();
        rig.worker.track("claude", Source::Claude { session_id: "abc".into() });
        let log = rig.claude_log("abc");
        append(&log, CLAUDE_ASK);
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.poll().unwrap(), 0);
        append(&log, CLAUDE_REPLY);
        assert_eq!(rig.worker.poll().unwrap(), 1);
        let transcript = rig.transcript();
        assert_eq!(transcript.matches("add rate limiting").count(), 1, "{transcript}");
        assert!(transcript.find("add rate limiting").unwrap() < transcript.find("Limiter added.").unwrap());
    }

    #[test]
    fn a_log_that_appears_later_is_picked_up_then() {
        let mut rig = rig();
        rig.worker.track("claude", Source::Claude { session_id: "late".into() });
        assert_eq!(rig.worker.poll().unwrap(), 0);
        assert_eq!(rig.transcript(), "", "no file is created until there is something to say");
        append(&rig.claude_log("late"), CLAUDE_ASK);
        assert_eq!(rig.worker.poll().unwrap(), 1);
    }

    #[test]
    fn other_claude_sessions_in_the_same_folder_are_not_copied() {
        let mut rig = rig();
        rig.worker.track("claude", Source::Claude { session_id: "mine".into() });
        append(&rig.claude_log("someone-elses"), CLAUDE_ASK);
        assert_eq!(rig.worker.poll().unwrap(), 0);
    }

    #[test]
    fn the_codex_session_that_began_here_after_launch_is_found() {
        let mut rig = rig();
        let project = rig.paths.project.clone();
        // an older session in this project, and a new one somewhere else
        let old = rig.codex_log("old", &project, "2000-01-01T00:00:00Z");
        let elsewhere = rig.codex_log("elsewhere", Path::new("/some/other/project"), "2026-12-02T20:00:00Z");
        let mine = rig.codex_log("mine", &project, "2026-12-02T20:00:00Z");
        for log in [&old, &elsewhere] {
            append(log, &CODEX_ASK.replace("now write the tests", "not for this transcript"));
        }
        append(&mine, CODEX_ASK);
        append(&mine, CODEX_REPLY);

        rig.worker.track("codex", Source::Codex { started: long_ago() });
        assert_eq!(rig.worker.poll().unwrap(), 2);
        let transcript = rig.transcript();
        assert!(transcript.contains("**You** to codex"), "{transcript}");
        assert!(transcript.contains("Tests written."), "{transcript}");
        assert!(!transcript.contains("not for this transcript"), "{transcript}");
    }

    #[test]
    fn a_codex_version_that_logs_each_message_in_two_forms_is_copied_once() {
        // codex 0.172 wrote both the old event and the new completed item
        let mut rig = rig();
        let project = rig.paths.project.clone();
        let log = rig.codex_log("both", &project, "2026-12-02T20:00:00Z");
        append(&log, CODEX_ASK);
        append(
            &log,
            r#"{"timestamp":"2026-12-02T20:01:00Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"now write the tests"}]}}}"#,
        );
        append(&log, CODEX_REPLY);
        append(
            &log,
            r#"{"timestamp":"2026-12-02T20:02:00Z","type":"event_msg","payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"type":"Text","text":"Tests written."}]}}}"#,
        );
        rig.worker.track("codex", Source::Codex { started: long_ago() });
        assert_eq!(rig.worker.poll().unwrap(), 2);
        let transcript = rig.transcript();
        assert_eq!(transcript.matches("now write the tests").count(), 1, "{transcript}");
        assert_eq!(transcript.matches("Tests written.").count(), 1, "{transcript}");
    }

    #[test]
    fn both_agents_share_one_transcript_and_the_state_follows_the_newest_request() {
        let mut rig = rig();
        let project = rig.paths.project.clone();
        rig.worker.track("claude", Source::Claude { session_id: "c1".into() });
        rig.worker.track("codex", Source::Codex { started: long_ago() });
        let claude = rig.claude_log("c1");
        append(&claude, CLAUDE_ASK);
        append(&claude, CLAUDE_REPLY);
        rig.worker.poll().unwrap();

        let codex = rig.codex_log("x1", &project, "2026-12-02T20:00:00Z");
        append(&codex, CODEX_ASK);
        append(&codex, CODEX_REPLY);
        rig.worker.poll().unwrap();

        let transcript = rig.transcript();
        assert!(transcript.find("Limiter added.").unwrap() < transcript.find("now write the tests").unwrap());
        assert_eq!(transcript.matches("## claude session").count(), 1, "{transcript}");
        assert_eq!(transcript.matches("## codex session").count(), 1, "{transcript}");

        let state = rig.state();
        let latest = &state[state.find("## Latest request").unwrap()..state.find("## Last reply").unwrap()];
        assert!(latest.contains("now write the tests") && latest.contains("codex"), "{state}");
        assert!(state[state.find("## Earlier requests").unwrap()..].contains("add rate limiting"), "{state}");
    }

    #[test]
    fn notes_added_to_the_state_file_survive_the_next_update() {
        let mut rig = rig();
        rig.worker.track("claude", Source::Claude { session_id: "n1".into() });
        let log = rig.claude_log("n1");
        append(&log, CLAUDE_ASK);
        rig.worker.poll().unwrap();
        let state_path = rig.paths.data_dir.join("state.md");
        append(&state_path, "Decision: token bucket.");
        append(&log, CLAUDE_REPLY);
        rig.worker.poll().unwrap();
        let state = rig.state();
        assert!(state.contains("Limiter added."), "{state}");
        assert!(state.trim_end().ends_with("Decision: token bucket."), "{state}");
    }

    const CLAUDE_LIMIT: &str = r#"{"type":"assistant","isApiErrorMessage":true,"error":"rate_limit","quotaLimits":{"resetsAt":1794988800},"message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your session limit · resets 3:45pm"}]}}"#;
    const CODEX_USAGE: &str = r#"{"type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":22.0,"window_minutes":300,"resets_at":1795983217},"secondary":null}}}"#;

    #[test]
    fn limits_and_usage_found_in_the_logs_are_reported() {
        let mut rig = rig();
        let project = rig.paths.project.clone();
        rig.worker.track("claude", Source::Claude { session_id: "s1".into() });
        rig.worker.track("codex", Source::Codex { started: long_ago() });
        let claude = rig.claude_log("s1");
        append(&claude, CLAUDE_ASK);
        append(&claude, CLAUDE_LIMIT);
        append(&rig.codex_log("u1", &project, "2026-12-02T20:00:00Z"), CODEX_USAGE);
        rig.worker.poll().unwrap();

        let signals = rig.worker.take_signals();
        assert!(
            matches!(&signals[0], Signal::LimitHit { agent, resets_at: Some(1794988800), .. } if agent == "claude"),
            "{signals:?}"
        );
        assert!(
            matches!(&signals[1], Signal::Usage { agent, windows } if agent == "codex" && windows.len() == 1),
            "{signals:?}"
        );
        assert_eq!(signals.len(), 2);
        assert!(rig.worker.take_signals().is_empty(), "each signal is handed out once");
        assert!(
            rig.transcript().contains("You've hit your session limit"),
            "the user-facing line is part of the conversation"
        );
    }

    /// What codex writes after a request: how full its windows are.
    fn codex_usage_at(at: &str, five_hours: f32, week: f32) -> String {
        serde_json::json!({
            "timestamp": at, "type": "event_msg",
            "payload": {"type": "token_count", "rate_limits": {
                "primary": {"used_percent": five_hours, "window_minutes": 300, "resets_at": 1_796_415_102u64},
                "secondary": {"used_percent": week, "window_minutes": 10080, "resets_at": 1_796_907_047u64}
            }}
        })
        .to_string()
    }

    fn week_used(signals: &[Signal]) -> Vec<f32> {
        signals
            .iter()
            .filter_map(|signal| match signal {
                Signal::Usage { agent, windows } if agent == "codex" => windows.last().map(|week| week.used_percent),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn codex_usage_is_taken_from_whichever_of_its_sessions_reported_last() {
        // seen 2026-12-04: alb showed codex's week at 22% when it was 44%.
        // The figure only moved when a session this alb had started
        // finished a turn, and codex had been at work in another window.
        let mut rig = rig();
        let elsewhere = rig.codex_log("other", Path::new("/elsewhere"), "2026-12-01T00:00:00Z");
        append(&elsewhere, &codex_usage_at("2026-12-04T17:00:00.000Z", 31.0, 44.0));
        rig.worker.track("codex", Source::Codex { started: SystemTime::now() });
        rig.worker.poll().unwrap();
        assert_eq!(week_used(&rig.worker.take_signals()), [44.0]);
        assert_eq!(rig.transcript(), "", "nothing said in that session is copied");

        // nothing new since: nothing is said twice
        rig.worker.refresh_codex_usage();
        assert_eq!(week_used(&rig.worker.take_signals()), Vec::<f32>::new());

        // a later report in the same session, after a line that is not one
        append(&elsewhere, CODEX_REPLY);
        append(&elsewhere, &codex_usage_at("2026-12-04T17:05:00.000Z", 35.0, 45.0));
        append(&elsewhere, CODEX_REPLY);
        rig.worker.refresh_codex_usage();
        assert_eq!(week_used(&rig.worker.take_signals()), [45.0]);
    }

    #[test]
    fn codex_usage_is_known_before_codex_is_ever_started() {
        // seen 2026-12-04: the first choice of the day was made on a figure
        // days old, because nobody had opened codex's tab yet
        let mut rig = rig();
        let elsewhere = rig.codex_log("other", Path::new("/elsewhere"), "2026-12-01T00:00:00Z");
        append(&elsewhere, &codex_usage_at("2026-12-04T17:00:00.000Z", 31.0, 44.0));
        rig.worker.poll().unwrap();
        rig.worker.watch_codex_usage("codex");
        rig.worker.poll().unwrap();
        assert_eq!(week_used(&rig.worker.take_signals()), [44.0]);
    }

    #[test]
    fn the_running_mirror_reports_codex_usage_with_no_codex_session_of_its_own() {
        let rig = rig();
        let elsewhere = rig.codex_log("other", Path::new("/elsewhere"), "2026-12-01T00:00:00Z");
        append(&elsewhere, &codex_usage_at("2026-12-04T17:00:00.000Z", 31.0, 44.0));
        let (tx, rx) = mpsc::channel();
        let mirror = Mirror::start(rig.paths.clone(), Duration::from_secs(3600), move |signal| {
            let _ = tx.send(signal);
        });
        mirror.watch_codex_usage("codex");
        let signal = rx.recv_timeout(Duration::from_secs(5)).expect("a usage report");
        assert_eq!(week_used(&[signal]), [44.0]);
    }

    #[test]
    fn an_older_report_never_replaces_a_newer_one() {
        let mut rig = rig();
        let project = rig.paths.project.clone();
        rig.worker.track("codex", Source::Codex { started: long_ago() });
        // this alb's own session reported at 17:10
        let ours = rig.codex_log("ours", &project, "2026-12-04T17:00:00Z");
        append(&ours, &codex_usage_at("2026-12-04T17:10:00.000Z", 40.0, 50.0));
        rig.worker.poll().unwrap();
        assert_eq!(week_used(&rig.worker.take_signals()), [50.0]);
        // a session elsewhere was written to later, but its last report is older
        let elsewhere = rig.codex_log("zz-other", Path::new("/elsewhere"), "2026-12-01T00:00:00Z");
        append(&elsewhere, &codex_usage_at("2026-12-04T17:05:00.000Z", 35.0, 45.0));
        append(&elsewhere, CODEX_REPLY);
        rig.worker.refresh_codex_usage();
        assert_eq!(week_used(&rig.worker.take_signals()), Vec::<f32>::new(), "still 50%");
    }

    #[test]
    fn codex_usage_is_found_at_the_end_of_a_very_long_log() {
        // one of the real logs was 81 MB: only its end is read
        let mut rig = rig();
        let long = rig.codex_log("long", Path::new("/elsewhere"), "2026-12-01T00:00:00Z");
        let filler = format!("{}\n", CODEX_REPLY.replace("Tests written.", &"x".repeat(2000)));
        let mut text = String::new();
        text.push_str(&format!("{}\n", codex_usage_at("2026-12-04T10:00:00.000Z", 1.0, 2.0)));
        for _ in 0..400 {
            text.push_str(&filler);
        }
        text.push_str(&format!("{}\n", codex_usage_at("2026-12-04T17:00:00.000Z", 31.0, 44.0)));
        fs::OpenOptions::new().append(true).open(&long).unwrap().write_all(text.as_bytes()).unwrap();
        rig.worker.track("codex", Source::Codex { started: SystemTime::now() });
        rig.worker.poll().unwrap();
        assert_eq!(week_used(&rig.worker.take_signals()), [44.0]);
    }

    #[test]
    fn nobody_looks_at_codex_logs_when_codex_is_not_one_of_the_agents() {
        let mut rig = rig();
        let elsewhere = rig.codex_log("other", Path::new("/elsewhere"), "2026-12-01T00:00:00Z");
        append(&elsewhere, &codex_usage_at("2026-12-04T17:00:00.000Z", 31.0, 44.0));
        rig.worker.track("claude", Source::Claude { session_id: "n1".into() });
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.take_signals(), []);
    }

    #[test]
    fn working_is_reported_once_per_session_and_again_after_trouble() {
        let mut rig = rig();
        rig.worker.track("claude", Source::Claude { session_id: "w1".into() });
        let log = rig.claude_log("w1");
        let reply = CLAUDE_REPLY.replace(r#""message":{"#, r#""message":{"model":"claude-haiku-5-5","#);
        append(&log, &reply);
        append(&log, &reply);
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.take_signals(), [Signal::Working { agent: "claude".into() }]);

        append(&log, CLAUDE_LIMIT);
        append(&log, &reply);
        rig.worker.poll().unwrap();
        let signals = rig.worker.take_signals();
        assert!(matches!(signals[0], Signal::LimitHit { .. }), "{signals:?}");
        assert_eq!(signals[1], Signal::Working { agent: "claude".into() });
    }

    #[test]
    fn usage_written_by_the_status_line_helper_is_reported_when_it_changes() {
        let mut rig = rig();
        let file = rig.paths.data_dir.join("claude-usage.json");
        rig.worker.watch_usage("claude", file.clone());
        rig.worker.poll().unwrap();
        assert!(rig.worker.take_signals().is_empty(), "no file yet");

        fs::write(&file, r#"{"rate_limits":{"five_hour":{"used_percentage":12,"resets_at":1900000000}}}"#).unwrap();
        rig.worker.poll().unwrap();
        let signals = rig.worker.take_signals();
        assert!(
            matches!(&signals[..], [Signal::Usage { agent, windows }] if agent == "claude" && windows[0].used_percent == 12.0),
            "{signals:?}"
        );
        rig.worker.poll().unwrap();
        assert!(rig.worker.take_signals().is_empty(), "the same contents are not reported twice");

        fs::write(&file, r#"{"rate_limits":{"five_hour":{"used_percentage":13,"resets_at":1900000000}}}"#).unwrap();
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.take_signals().len(), 1);
    }

    #[test]
    fn claude_is_given_a_status_line_helper_only_when_the_user_has_none() {
        let rig = rig();
        let spec = AgentSpec { name: "claude".into(), command: "claude".into(), args: vec![], env: Default::default() };
        let usage = rig.paths.data_dir.join("claude-usage.json");

        let mut paths = rig.paths.clone();
        paths.usage_capture = Some(UsageCapture { helper: PathBuf::from("/opt/my tools/alb"), file: usage.clone() });
        let mirror = Mirror::start(paths.clone(), Duration::from_millis(20), |_| {});
        let args = mirror.agent_starting(&spec, None);
        let at = args.iter().position(|a| a == "--settings").expect("a --settings argument");
        let settings: serde_json::Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(settings["statusLine"]["type"], "command");
        let command = settings["statusLine"]["command"].as_str().unwrap();
        assert_eq!(command, format!("'/opt/my tools/alb' __statusline '{}'", usage.display()));
        // a resumed session gets it too, or its usage would stop arriving
        assert!(mirror.agent_starting(&spec, Some(&args[1])).contains(&"--settings".to_string()));

        // the user's own --settings argument is left alone
        let mut own = spec.clone();
        own.args = vec!["--settings".into(), "{}".into()];
        assert!(!mirror.agent_starting(&own, None).contains(&"--settings".to_string()));

        // no capture configured (the user already has a status line): nothing added
        let plain = Mirror::start(rig.paths.clone(), Duration::from_millis(20), |_| {});
        assert!(!plain.agent_starting(&spec, None).contains(&"--settings".to_string()));
    }

    #[test]
    fn the_background_mirror_passes_signals_on() {
        let rig = rig();
        let (tx, rx) = std::sync::mpsc::channel();
        let mirror = Mirror::start(rig.paths.clone(), Duration::from_millis(20), move |signal| {
            let _ = tx.send(signal);
        });
        let spec = AgentSpec { name: "claude".into(), command: "claude".into(), args: vec![], env: Default::default() };
        let id = mirror.agent_starting(&spec, None)[1].clone();
        append(&rig.claude_log(&id), CLAUDE_LIMIT);
        let signal = rx.recv_timeout(Duration::from_secs(5)).expect("no signal arrived");
        assert!(matches!(signal, Signal::LimitHit { .. }), "{signal:?}");
    }

    #[test]
    fn a_restarted_app_adds_to_the_transcript_it_finds() {
        let mut rig = rig();
        fs::write(rig.paths.data_dir.join("transcript.md"), "# Conversation in this project\n\nearlier words\n")
            .unwrap();
        rig.worker.track("claude", Source::Claude { session_id: "r1".into() });
        append(&rig.claude_log("r1"), CLAUDE_ASK);
        rig.worker.poll().unwrap();
        let transcript = rig.transcript();
        assert!(transcript.contains("earlier words") && transcript.contains("add rate limiting"), "{transcript}");
        assert_eq!(transcript.matches("# Conversation in this project").count(), 1);
    }

    #[test]
    fn alb_names_the_claude_session_unless_the_user_already_chose_one() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!claude_session_is_chosen_by_user(&args(&["--model", "sonnet"])));
        for chosen in [
            &["--resume", "abc"][..],
            &["-r"],
            &["--continue"],
            &["-c"],
            &["--session-id", "x"],
            &["-p", "hi"],
            &["--print"],
        ] {
            assert!(claude_session_is_chosen_by_user(&args(chosen)), "{chosen:?}");
        }
    }

    #[test]
    fn starting_claude_through_the_mirror_adds_a_session_id_and_follows_it() {
        let rig = rig();
        let mirror = Mirror::start(rig.paths.clone(), Duration::from_millis(20), |_| {});
        let spec = AgentSpec {
            name: "claude".into(),
            command: "/usr/local/bin/claude".into(),
            args: vec![],
            env: Default::default(),
        };
        let extra = mirror.agent_starting(&spec, None);
        assert_eq!(extra[0], "--session-id");
        append(&rig.claude_log(&extra[1]), CLAUDE_ASK);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !rig.transcript().contains("add rate limiting") {
            assert!(std::time::Instant::now() < deadline, "the background mirror never copied the turn");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn resuming_a_claude_session_keeps_following_the_same_log() {
        let rig = rig();
        let mirror = Mirror::start(rig.paths.clone(), Duration::from_millis(20), |_| {});
        let spec = AgentSpec { name: "claude".into(), command: "claude".into(), args: vec![], env: Default::default() };
        let id = mirror.agent_starting(&spec, None)[1].clone();
        append(&rig.claude_log(&id), CLAUDE_ASK);
        // the same session, restarted on another model: no new id is handed out
        assert_eq!(mirror.agent_starting(&spec, Some(&id)), Vec::<String>::new());
        append(&rig.claude_log(&id), CLAUDE_REPLY);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !rig.transcript().contains("Limiter added.") {
            assert!(std::time::Instant::now() < deadline, "the turn after the resume was not copied");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(rig.transcript().matches("## claude session").count(), 1);
    }

    // ---- agy ---------------------------------------------------------------

    #[test]
    fn an_agy_conversation_is_found_by_what_was_typed_in_this_project() {
        // seen 2026-12-04: after agy answered, the next agent was told
        // "nothing from agy is in the transcript"
        let mut rig = rig();
        let project = rig.paths.project.clone();
        // a conversation someone began elsewhere at the same time
        rig.agy_typed("deploy the site", Path::new("/elsewhere"));
        append(&rig.agy_log("theirs"), &agy_asked("deploy the site"));
        rig.worker.track("agy", Source::Agy { started: long_ago() });
        assert_eq!(rig.worker.poll().unwrap(), 0, "nothing was typed in this project yet");

        rig.agy_typed("suggest a name for the flag", &project);
        let log = rig.agy_log("mine");
        append(&log, &agy_asked("suggest a name for the flag"));
        append(&log, &agy_replied("`--count-chars`"));
        assert_eq!(rig.worker.poll().unwrap(), 2);
        let transcript = rig.transcript();
        assert_eq!(transcript.matches("## agy session").count(), 1, "{transcript}");
        assert!(transcript.contains("suggest a name for the flag") && transcript.contains("`--count-chars`"));
        assert!(!transcript.contains("deploy the site"), "{transcript}");

        // the conversation goes on in the same file
        rig.agy_typed("and a short form?", &project);
        append(&log, &agy_asked("and a short form?"));
        append(&log, &agy_replied("`-c`"));
        assert_eq!(rig.worker.poll().unwrap(), 2);
        assert!(rig.state().contains("`-c`"), "{}", rig.state());
    }

    #[test]
    fn an_answer_from_agy_is_reported_as_agy_at_work() {
        // seen 2026-12-04: a refusal read off agy's screen kept it out for
        // days, although it answered a minute later. Nothing ever said so.
        let mut rig = rig();
        let project = rig.paths.project.clone();
        rig.worker.track("agy", Source::Agy { started: long_ago() });
        rig.agy_typed("reply with ok", &project);
        let log = rig.agy_log("mine");
        append(&log, &agy_asked("reply with ok"));
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.take_signals(), [], "a request alone proves nothing");
        append(&log, &agy_replied("ok"));
        append(&log, &agy_replied("and more"));
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.take_signals(), [Signal::Working { agent: "agy".into() }], "said once");

        // A refusal is only ever read off agy's screen, so nothing here
        // knows of one: every request that is answered says so anew.
        rig.agy_typed("and again", &project);
        append(&log, &agy_asked("and again"));
        append(&log, &agy_replied("ok"));
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.take_signals(), [Signal::Working { agent: "agy".into() }]);
    }

    #[test]
    fn an_agy_conversation_begun_before_this_run_is_not_taken_for_it() {
        let mut rig = rig();
        let project = rig.paths.project.clone();
        rig.agy_typed("an old question", &project);
        append(&rig.agy_log("old"), &agy_asked("an old question"));
        // the run begins after that was typed
        let started = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_400_100);
        rig.worker.track("agy", Source::Agy { started });
        assert_eq!(rig.worker.poll().unwrap(), 0);
        assert_eq!(rig.transcript(), "");
    }

    #[test]
    fn a_new_conversation_started_inside_agy_is_followed_in_place_of_the_old_one() {
        let mut rig = rig();
        let project = rig.paths.project.clone();
        rig.worker.track("agy", Source::Agy { started: long_ago() });
        rig.agy_typed("first question", &project);
        append(&rig.agy_log("one"), &agy_asked("first question"));
        rig.worker.poll().unwrap();
        // the user clears agy's conversation and asks something new
        rig.agy_typed("second question", &project);
        append(&rig.agy_log("two"), &agy_asked("second question"));
        append(&rig.agy_log("two"), &agy_replied("second answer"));
        assert_eq!(rig.worker.poll().unwrap(), 2);
        assert!(rig.transcript().contains("second answer"));
    }

    // ---- the brief -----------------------------------------------------------

    #[test]
    fn an_agent_can_be_told_what_the_others_said_since_it_last_took_part() {
        let mut rig = rig();
        rig.worker.track("claude", Source::Claude { session_id: "b1".into() });
        let log = rig.claude_log("b1");
        append(&log, CLAUDE_ASK);
        append(&log, CLAUDE_REPLY);
        rig.worker.poll().unwrap();
        assert_eq!(rig.worker.brief("claude"), None, "claude has seen all of it");
        let brief = rig.worker.brief("codex").unwrap();
        assert!(brief.starts_with("User to claude: add rate limiting\nclaude replied: Limiter added."), "{brief}");
        let record = rig.paths.data_dir.join("transcript.md");
        assert!(brief.ends_with(&format!("\n\nThe whole record is in {}.", record.display())), "{brief}");
    }

    #[test]
    fn the_record_is_named_from_the_project_folder_when_it_is_kept_there() {
        // The agents run in the project folder, so a path from there is
        // all they need, and the message carries no folder of the user's.
        let mut rig = rig();
        rig.paths.data_dir = rig.paths.project.join(".alb");
        fs::create_dir_all(&rig.paths.data_dir).unwrap();
        rig.worker = Worker::new(rig.paths.clone());
        rig.worker.track("claude", Source::Claude { session_id: "b2".into() });
        let log = rig.claude_log("b2");
        append(&log, CLAUDE_ASK);
        append(&log, CLAUDE_REPLY);
        rig.worker.poll().unwrap();
        let brief = rig.worker.brief("codex").unwrap();
        assert!(brief.ends_with("\n\nThe whole record is in .alb/transcript.md."), "{brief}");
    }

    #[test]
    fn the_running_mirror_gives_a_brief_that_includes_what_was_logged_a_moment_ago() {
        // the mirror looks at the logs once a second; a message sent right
        // after a reply must still carry that reply
        let rig = rig();
        let mirror = Mirror::start(rig.paths.clone(), Duration::from_secs(3600), |_| {});
        let spec = AgentSpec { name: "codex".into(), command: "codex".into(), args: vec![], env: Default::default() };
        mirror.agent_starting(&spec, None);
        let log = rig.codex_log("m1", &rig.paths.project, "2099-01-01T00:00:00Z");
        append(&log, CODEX_ASK);
        append(&log, CODEX_REPLY);
        let brief = mirror.brief("claude").unwrap();
        assert!(brief.starts_with("User to codex: now write the tests\ncodex replied: Tests written."), "{brief}");
    }

    #[test]
    fn other_programs_are_started_without_extra_arguments() {
        let rig = rig();
        let mirror = Mirror::start(rig.paths.clone(), Duration::from_millis(20), |_| {});
        let spec = |command: &str, args: &[&str]| AgentSpec {
            name: "x".into(),
            command: command.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: Default::default(),
        };
        assert_eq!(mirror.agent_starting(&spec("codex", &[]), None), Vec::<String>::new());
        assert_eq!(mirror.agent_starting(&spec("agy", &[]), None), Vec::<String>::new());
        assert_eq!(mirror.agent_starting(&spec("/bin/bash", &[]), None), Vec::<String>::new());
        assert_eq!(mirror.agent_starting(&spec("claude", &["--continue"]), None), Vec::<String>::new());
    }

    #[test]
    fn a_claude_session_holds_a_conversation_once_claude_has_written_its_log() {
        // Claude Code creates the log with the first message; a session
        // without one cannot be resumed
        let rig = rig();
        let spec = |command: &str| AgentSpec {
            name: "a".into(),
            command: command.into(),
            args: vec![],
            env: std::collections::BTreeMap::new(),
        };
        let mirror = Mirror::start(rig.paths.clone(), Duration::from_secs(3600), |_| {});
        assert_eq!(mirror.has_conversation(&spec("claude"), "abc"), Some(false));
        fs::write(rig.claude_log("abc"), "{}\n").unwrap();
        assert_eq!(mirror.has_conversation(&spec("claude"), "abc"), Some(true));
        assert_eq!(mirror.has_conversation(&spec("codex"), "abc"), None, "alb cannot tell for other CLIs");
    }
}
