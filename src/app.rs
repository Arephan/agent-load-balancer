//! The state of a running alb: which agents are up, which one is on screen,
//! where typing goes, and what every key, click and byte of agent output does.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};

use crate::checkpoint::snapshot;
use crate::config::{AgentKind, AgentSpec, Config};
use crate::history::History;
use crate::keys::{KeyModes, MouseEncoding, encode_key, encode_mouse, encode_paste};
use crate::limits::screen_signal;
use crate::pane::{Pane, PaneEvent, SpawnSpec};
use crate::prompt::{
    COMMANDS, PromptLine, Submission, Target, is_cli_command, is_own_command, is_shell_line, parse_submission,
};
use crate::quota::{Health, Pace, Quotas, Signal, Standing};
use crate::ready::{input_ready, model_family, shows_message, still_shows_message};
use crate::router::{Ask, Candidate, Decision, Router, Stay, TaskType};
use crate::talk::Talk;
use crate::term::{Emulator, HostColors};
use crate::transcript::{MOVED_NOTE, PLAN_NOTE};
use crate::ui::{self, Body, Selection, TabMark, TabNote, TabView, Usage, View};

/// Everything that can happen to the app.
pub enum AppEvent {
    /// Keyboard, mouse, paste, resize or focus change from the terminal.
    Term(Event),
    /// Something from an agent program. `generation` tells a restarted
    /// agent's events from those of the process it replaced.
    Pane { tab: usize, generation: u64, event: PaneEvent },
    /// Limit, login or usage news about an agent's subscription.
    Signal(Signal),
    /// A background loop finished one run.
    Job { id: String, agent: String, code: i32, tail: String, limit: bool },
}

/// Told about every agent just before it starts, so its session log can be
/// followed. May return extra arguments for the agent's command line.
/// `resume` is the session id when the agent is being restarted to carry on
/// the same conversation.
pub trait SessionWatch: Send {
    fn agent_starting(&self, spec: &AgentSpec, resume: Option<&str>) -> Vec<String>;

    /// Whether anything has been said in the agent's session, when that can
    /// be told. A session without a message cannot be resumed.
    fn has_conversation(&self, _spec: &AgentSpec, _session_id: &str) -> Option<bool> {
        None
    }

    /// What `reader` has not seen of the conversation the other agents
    /// held, for a message that is about to be handed to it. `None` when
    /// there is nothing to tell or nothing is known.
    fn brief(&self, _reader: &str) -> Option<String> {
        None
    }
}

/// Where typing goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    /// Straight into the agent on screen, as if alb were not there.
    Agent,
    /// Into the ALB prompt bar.
    Prompt,
}

/// What the app is handed from outside.
pub struct Env {
    pub colors: HostColors,
    /// Where the agents run.
    pub cwd: PathBuf,
    /// Where agents are told to save plans.
    pub plans_dir: PathBuf,
    pub watch: Option<Box<dyn SessionWatch>>,
    /// The git repository the agents work in, for snapshots before a handoff.
    pub repo_root: Option<PathBuf>,
    /// Where quota state is kept between runs.
    pub state_file: Option<PathBuf>,
    /// Where the messages typed into the prompt bar are kept between runs,
    /// for the up arrow. `None`: they are remembered until alb closes.
    pub history_file: Option<PathBuf>,
}

/// How long alb waits for things. Tests shorten these.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How long an agent gets to show its input box before alb hands the
    /// task back to the prompt bar.
    pub ready_timeout: Duration,
    /// How long a planning agent must stay silent before alb takes the plan
    /// as finished.
    pub plan_quiet: Duration,
    /// How long the user has to cancel before a task is handed to another
    /// agent.
    pub handoff_delay: Duration,
    /// The shortest interval a background loop may have.
    pub loop_min: Duration,
    /// How long an agent's input box must be gone before alb takes what is
    /// on screen for a question and sends the keys to the agent.
    pub ask_settle: Duration,
    /// For an agent that has not shown its input box yet: how long its
    /// screen must stand still before it counts as a question. A program
    /// that is still starting keeps drawing.
    pub ask_stuck: Duration,
    /// How long a conversation may rest before the next message counts as
    /// a new task, free to go to whichever agent has the most quota left.
    pub conversation_idle: Duration,
    /// How long an agent must draw without a break to count as at work,
    /// which keeps its conversation going. A redraw is over much sooner.
    pub working_for: Duration,
    /// How long after an arrow key went to the agent the up arrow still
    /// follows it there: a list of the agent's is being walked.
    pub arrows_stay: Duration,
    /// How long after Enter the agent's box is looked at again. A message
    /// that is still in it was not taken, and Enter is pressed once more.
    pub enter_again: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            ready_timeout: Duration::from_secs(45),
            plan_quiet: Duration::from_secs(2),
            handoff_delay: Duration::from_secs(3),
            loop_min: Duration::from_secs(60),
            ask_settle: Duration::from_millis(250),
            ask_stuck: Duration::from_millis(1500),
            conversation_idle: Duration::from_secs(15 * 60),
            working_for: Duration::from_secs(2),
            arrows_stay: Duration::from_secs(30),
            enter_again: Duration::from_millis(700),
        }
    }
}

/// True only for an unambiguous answer that authorizes building a plan.
/// Anything that also asks for a change stays with the planner instead.
fn clearly_approves_plan(text: &str) -> bool {
    let normalized: String = text
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            '\'' | '’' => None,
            c if c.is_alphanumeric() => Some(c),
            _ => Some(' '),
        })
        .collect();
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }
    let has = |phrase: &[&str]| words.windows(phrase.len()).any(|window| window == phrase);

    let denied = [
        &["not", "approved"][..],
        &["isnt", "approved"][..],
        &["wasnt", "approved"][..],
        &["hasnt", "been", "approved"][..],
        &["dont", "approve"][..],
        &["do", "not", "approve"][..],
        &["dont", "build"][..],
        &["do", "not", "build"][..],
        &["dont", "proceed"][..],
        &["do", "not", "proceed"][..],
        &["not", "yet"][..],
        &["hold", "off"][..],
    ];
    if denied.iter().any(|phrase| has(phrase)) {
        return false;
    }

    // An approval plus an edit is still a request to revise the saved plan.
    let asks_for_change = words.iter().any(|word| {
        matches!(
            *word,
            "but"
                | "except"
                | "however"
                | "unless"
                | "change"
                | "changes"
                | "revise"
                | "revision"
                | "update"
                | "edit"
                | "adjust"
                | "modify"
                | "instead"
                | "before"
                | "first"
        )
    });
    if asks_for_change {
        return false;
    }

    let starts_like_a_question = matches!(
        words[0],
        "is" | "are"
            | "was"
            | "were"
            | "what"
            | "why"
            | "how"
            | "when"
            | "where"
            | "who"
            | "does"
            | "did"
            | "can"
            | "could"
            | "should"
            | "would"
    );
    if text.contains('?') || starts_like_a_question {
        return false;
    }

    let short_answer = matches!(
        words.as_slice(),
        ["yes"]
            | ["y"]
            | ["yep"]
            | ["yeah"]
            | ["ok"]
            | ["okay"]
            | ["sure"]
            | ["approved"]
            | ["proceed"]
            | ["do", "it"]
            | ["build", "it"]
            | ["ship", "it"]
    );
    short_answer
        || has(&["plan", "is", "approved"])
        || has(&["this", "is", "approved"])
        || has(&["i", "approve"])
        || has(&["we", "approve"])
        || has(&["looks", "good"])
        || has(&["look", "good"])
        || has(&["sounds", "good"])
        || has(&["sound", "good"])
        || has(&["go", "ahead"])
        || has(&["build", "it"])
        || has(&["build", "the", "plan"])
        || has(&["implement", "it"])
        || has(&["implement", "the", "plan"])
        || has(&["ship", "it"])
}

/// One thing alb does to an agent on the user's behalf, in order.
#[derive(Clone, Debug)]
enum Step {
    /// Hold until the agent's own input box is on screen.
    WaitReady,
    Paste(String),
    Enter,
    /// Look at the box again after Enter. The message, and how often Enter
    /// was pressed for it.
    Taken(String, u8),
}

/// A plan an agent is writing, or one waiting for the user's yes or no.
struct PlanRun {
    tab: usize,
    generation: u64,
    path: PathBuf,
    /// When the request reached the agent.
    sent_at: Option<Instant>,
    /// Set when the agent has stopped: whether the plan file was written.
    finished: Option<bool>,
}

/// A task run unattended on a timer, in an agent's headless mode.
struct Job {
    id: String,
    every: Duration,
    task: String,
    runs: u32,
    next: Instant,
    running: bool,
    /// Who ran it last, as shown to the user.
    agent: String,
    /// Exit code and last line of output of the last finished run.
    last: Option<(i32, String)>,
    /// Why the last attempt did not run.
    waiting: Option<String>,
    /// Process id of the run in flight, so it can be stopped.
    pid: Arc<AtomicU32>,
}

/// The command that runs `task` once without a terminal, for the CLIs that
/// have such a mode.
fn headless_command(spec: &AgentSpec, model: Option<&str>, task: &str) -> Option<Vec<String>> {
    let mut args = spec.args.clone();
    let model_fixed = args.iter().any(|arg| arg == "--model" || arg == "-m");
    let (run, model_flag): (&[&str], &str) = match spec.kind() {
        AgentKind::Claude | AgentKind::Agy => (&["-p"], "--model"),
        AgentKind::Codex => (&["exec"], "-m"),
        AgentKind::Gemini => (&["-p"], "-m"),
        AgentKind::Other => return None,
    };
    args.extend(run.iter().map(|part| part.to_string()));
    args.push(task.to_string());
    if let Some(model) = model.filter(|_| !model_fixed) {
        args.extend([model_flag.to_string(), model.to_string()]);
    }
    Some(args)
}

/// Words a CLI prints when a subscription limit stops a headless run.
const LIMIT_WORDS: [&str; 5] =
    ["You've hit your", "usage limit", "quota reached", "exhausted your quota", "Usage limit reached"];

/// Where a message would go: worked out without sending anything, so the
/// status line can say it while the message is still being typed.
struct Routed {
    task: TaskType,
    decision: Decision,
    /// The agent the conversation is with, when the message leaves it.
    from: Option<String>,
}

/// How a tab will run what the router chose for it.
struct Fit {
    /// The agent and the model that will really run.
    shown: String,
    /// Why that is not the model the router chose, when it is not.
    kept: Option<String>,
    /// The model the program is restarted on, and whether its conversation
    /// comes along.
    change: Option<(String, bool)>,
}

/// A task about to be moved off an agent that can no longer run it.
struct Handoff {
    from: usize,
    due: Instant,
    /// Who it is going to, as shown to the user.
    to: String,
    /// Why, as it reads after the agent's name: "hit its limit".
    reason: &'static str,
}

/// The name quota is filed under when a subscription counts each family of
/// models on its own. agy does: its Gemini models share one allowance and
/// its Claude models another, so `agy:gemini` can be out while `agy:claude`
/// still has room. Everyone else has one allowance and no such key.
fn family_key(kind: AgentKind, agent: &str, model: Option<&str>) -> Option<String> {
    if kind != AgentKind::Agy {
        return None;
    }
    let family = model?.split('-').next()?;
    Some(format!("{agent}:{family}"))
}

/// The CLIs whose input box alb can tell from a question on screen.
fn readable(kind: AgentKind) -> bool {
    matches!(kind, AgentKind::Claude | AgentKind::Codex | AgentKind::Agy)
}

/// Asks the run in flight, if any, to end.
fn stop_process(pid: &AtomicU32) {
    if let Ok(pid) = libc::pid_t::try_from(pid.load(Ordering::SeqCst))
        && pid > 0
    {
        // SAFETY: kill only sends a signal to the process id given.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
}

impl Drop for App {
    /// Loops belong to the running alb: when it goes, their runs go too.
    fn drop(&mut self) {
        for job in &self.jobs {
            stop_process(&job.pid);
        }
    }
}

/// Seconds since 1970, the clock the CLIs use for reset times.
fn epoch_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

enum TabState {
    NotStarted,
    Running,
    Exited(u32),
    /// The program could not be started. Holds the reason.
    Failed(String),
}

struct Tab {
    spec: AgentSpec,
    emu: Emulator,
    pane: Option<Pane>,
    state: TabState,
    generation: u64,
    /// Rang the bell or sent a notification while another tab was on screen.
    attention: bool,
    /// The model alb last asked this agent for. `None`: its own default.
    model: Option<String>,
    /// The id alb gave this agent's session, when it could. Lets the same
    /// conversation be carried on after a restart.
    session_id: Option<String>,
    /// Something has been typed into this session, by the user or by alb,
    /// so there is a conversation that a restart would lose.
    used: bool,
    /// The last routing decision for this agent, for the status line.
    why: Option<String>,
    /// What alb still has to type into this agent.
    steps: VecDeque<Step>,
    /// When alb stops waiting for the input box.
    give_up_at: Option<Instant>,
    /// The task as the user wrote it, handed back if alb gives up.
    task_text: Option<String>,
    /// The last task alb sent here, in the user's words: what to move if
    /// this agent can no longer run it.
    last_task: Option<String>,
    /// The limit notice already read off this agent's screen.
    notice_seen: Option<String>,
    /// Earliest moment for the next step, so keys are not sent in a burst.
    not_before: Option<Instant>,
    /// What alb pasted into the input box and has not pressed Enter for
    /// yet, and when.
    pasted: Option<(String, Instant)>,
    /// The box went away between the paste and the Enter, so the Enter
    /// was never pressed.
    box_lost: bool,
    /// The last thing alb typed here was a command of the CLI's own or a
    /// line for its shell: not a task another agent could carry on.
    own_command: bool,
    /// Enter was pressed as often as alb will press it and the message is
    /// still in the agent's box.
    unsent: bool,
    /// Since when the input box has been showing without a break.
    ready_since: Option<Instant>,
    last_output: Option<Instant>,
    /// Since when this agent has been drawing without its input box.
    box_gone_since: Option<Instant>,
    /// The input box has been on screen at least once since the start.
    seen_ready: bool,
    /// Whether the conversation in this session is still going.
    talk: Talk,
    /// At work at the last look. When that ends out of view, the tab says so.
    was_working: bool,
    /// Finished a piece of work while another tab was on screen, and has
    /// not been looked at since.
    finished_unseen: bool,
    /// What the tab line said about this agent at the last look.
    note: TabNote,
}

impl Tab {
    fn running(&self) -> bool {
        matches!(self.state, TabState::Running)
    }

    fn write(&self, bytes: Vec<u8>) {
        if let Some(pane) = &self.pane {
            pane.write(bytes);
        }
    }
}

/// A moment at which to wake an agent that may have suspended itself.
struct Pending {
    due: Instant,
    tab: usize,
    generation: u64,
}

struct Notice {
    text: String,
    until: Instant,
}

enum Hotkey {
    TogglePrompt,
    Tab(usize),
    /// The tab this many places to the right; -1 is the one to the left.
    Cycle(isize),
    /// Pages to scroll back: 1 is older, -1 is newer.
    Scroll(isize),
}

/// A page of alb's own that covers the agent's screen until a key closes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    Usage,
    Loops,
    Help,
}

/// A command being typed straight into the agent after a slash, so that
/// the CLI's own menu shows what there is to choose from.
struct Slash {
    /// What was typed, the slash included.
    typed: String,
    /// False once a key went to the agent whose effect on its input box
    /// alb cannot know: an arrow or a tab in its menu, a paste, a click.
    known: bool,
}

/// Keys alb keeps for itself whichever part has focus. Chosen so that none
/// of them is a key claude, codex or agy uses. Function keys are not on the
/// list for that reason: codex opens its warnings with F2. Shift with the
/// left and right arrows needs no setting in the terminal, which alt with
/// a digit does on a Mac.
fn hotkey(key: &KeyEvent, tabs: usize) -> Option<Hotkey> {
    let mods = key.modifiers;
    match key.code {
        // Terminals without the kitty keyboard protocol send ctrl+\ as the
        // byte 0x1c, which crossterm reports as ctrl+4.
        KeyCode::Char('\\' | '4') if mods == KeyModifiers::CONTROL => Some(Hotkey::TogglePrompt),
        KeyCode::Char(c @ '1'..='9') if mods == KeyModifiers::ALT => {
            let index = c as usize - '1' as usize;
            (index < tabs).then_some(Hotkey::Tab(index))
        }
        KeyCode::Left if mods == KeyModifiers::SHIFT && tabs > 1 => Some(Hotkey::Cycle(-1)),
        KeyCode::Right if mods == KeyModifiers::SHIFT && tabs > 1 => Some(Hotkey::Cycle(1)),
        KeyCode::PageUp if mods == KeyModifiers::SHIFT => Some(Hotkey::Scroll(1)),
        KeyCode::PageDown if mods == KeyModifiers::SHIFT => Some(Hotkey::Scroll(-1)),
        _ => None,
    }
}

const WHEEL_LINES: isize = 3;
/// How long a half-drawn frame is held back before it is shown anyway.
const SYNC_PATIENCE: Duration = Duration::from_millis(150);
/// Gap between pasting a task into an agent and pressing Enter for it, so
/// the agent sees a finished paste and then a separate key.
const SUBMIT_DELAY: Duration = Duration::from_millis(150);

pub struct App {
    cfg: Config,
    tabs: Vec<Tab>,
    active: usize,
    focus: Focus,
    prompt: PromptLine,
    notice: Option<Notice>,
    /// Terminal size as (columns, rows).
    size: (u16, u16),
    colors: HostColors,
    cwd: PathBuf,
    tx: SyncSender<AppEvent>,
    pending: Vec<Pending>,
    quit_armed_until: Option<Instant>,
    should_quit: bool,
    mouse: bool,
    selection: Option<Selection>,
    selecting: bool,
    copied: Option<String>,
    tab_hitboxes: Vec<Rect>,
    host_out: Vec<u8>,
    host_title: String,
    host_cursor_style: vt100::CursorStyle,
    /// Set by ALB_TRACE_DIR: every byte an agent writes is also appended to
    /// `<dir>/<agent>.raw`, for working out why something drew wrongly.
    trace_dir: Option<PathBuf>,
    watch: Option<Box<dyn SessionWatch>>,
    router: Router,
    /// `/pin`: the agent every task goes to.
    pin: Option<String>,
    plans_dir: PathBuf,
    timing: Timing,
    plan: Option<PlanRun>,
    /// When the user last typed into an agent directly.
    last_agent_key: Option<Instant>,
    quotas: Quotas,
    state_file: Option<PathBuf>,
    repo_root: Option<PathBuf>,
    handoff: Option<Handoff>,
    /// Agents that were out of quota at the last look, to say when one returns.
    cooling: Vec<String>,
    /// A page of alb's own is covering the agent's screen.
    panel: Option<Panel>,
    /// How many lines of that page have been scrolled past.
    panel_scroll: usize,
    /// How many tasks alb has sent to each agent since it started.
    sent: Vec<(String, u32)>,
    jobs: Vec<Job>,
    jobs_started: u32,
    /// Messages sent from the prompt bar earlier, for the up arrow.
    history: History,
    /// A CLI command being typed straight into the agent after a slash.
    slash: Option<Slash>,
    /// When an arrow key last went from the bar to the agent, with no
    /// other key pressed since: a list of the agent's is being walked.
    agent_arrow_at: Option<Instant>,
    /// The down arrow has just come back out of the earlier messages to
    /// the empty bar. One more press is one too many, and stays here.
    history_left: bool,
    /// The prompt bar as it was last drawn, every row of it, for clicks.
    prompt_area: Rect,
    /// Whether the cursor was in the prompt bar at the last look, to
    /// redraw when a question from the agent takes the keys or gives
    /// them back.
    bar_had_cursor: bool,
}

fn trace(dir: &std::path::Path, agent: &str, bytes: &[u8]) {
    use std::io::Write;
    let file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("{agent}.raw")));
    if let Ok(mut file) = file {
        let _ = file.write_all(bytes);
    }
}

impl App {
    /// Starts the first agent. `cols` and `rows` are the terminal size.
    pub fn new(cfg: Config, cols: u16, rows: u16, env: Env, tx: SyncSender<AppEvent>) -> App {
        let Env { colors, cwd, plans_dir, watch, repo_root, state_file, history_file } = env;
        let quotas = state_file.as_deref().map(Quotas::load).unwrap_or_default();
        let tabs = cfg
            .agents
            .iter()
            .map(|spec| Tab {
                spec: spec.clone(),
                emu: Emulator::new(1, 1, 0, colors),
                pane: None,
                state: TabState::NotStarted,
                generation: 0,
                attention: false,
                model: None,
                session_id: None,
                used: false,
                why: None,
                steps: VecDeque::new(),
                give_up_at: None,
                task_text: None,
                last_task: None,
                notice_seen: None,
                not_before: None,
                pasted: None,
                box_lost: false,
                own_command: false,
                unsent: false,
                ready_since: None,
                last_output: None,
                box_gone_since: None,
                seen_ready: false,
                talk: Talk::default(),
                was_working: false,
                finished_unseen: false,
                note: TabNote::Quiet,
            })
            .collect();
        let mut app = App {
            mouse: cfg.mouse,
            router: cfg.router.clone(),
            pin: None,
            plans_dir,
            timing: Timing::default(),
            plan: None,
            last_agent_key: None,
            quotas,
            state_file,
            repo_root,
            handoff: None,
            cooling: Vec::new(),
            panel: None,
            panel_scroll: 0,
            sent: Vec::new(),
            jobs: Vec::new(),
            jobs_started: 0,
            history: History::load(history_file),
            slash: None,
            agent_arrow_at: None,
            history_left: false,
            prompt_area: Rect::default(),
            bar_had_cursor: false,
            cfg,
            tabs,
            active: 0,
            focus: Focus::Agent,
            prompt: PromptLine::default(),
            notice: None,
            size: (cols, rows),
            colors,
            cwd,
            tx,
            pending: Vec::new(),
            quit_armed_until: None,
            should_quit: false,
            selection: None,
            selecting: false,
            copied: None,
            tab_hitboxes: Vec::new(),
            host_out: Vec::new(),
            host_title: String::new(),
            host_cursor_style: vt100::CursorStyle::Default,
            trace_dir: std::env::var_os("ALB_TRACE_DIR").map(PathBuf::from),
            watch,
        };
        if !app.tabs.is_empty() {
            app.start(0);
        }
        app.focus = app.home();
        app.bar_had_cursor = app.bar_has_cursor(Instant::now());
        app
    }

    pub fn set_timing(&mut self, timing: Timing) {
        self.timing = timing;
    }

    /// Shows a one-off message in the status line, for things that happened
    /// before the first frame.
    pub fn announce(&mut self, text: impl Into<String>) {
        self.notify(text, Duration::from_secs(8));
    }

    pub fn handle(&mut self, event: AppEvent) {
        match event {
            AppEvent::Term(Event::Key(key)) => self.on_key(key),
            AppEvent::Term(Event::Paste(text)) => self.on_paste(&text),
            AppEvent::Term(Event::Mouse(mouse)) => self.on_mouse(mouse),
            AppEvent::Term(Event::Resize(cols, rows)) => self.on_resize(cols, rows),
            AppEvent::Term(Event::FocusGained) => self.report_focus(self.active, true),
            AppEvent::Term(Event::FocusLost) => self.report_focus(self.active, false),
            AppEvent::Pane { tab, generation, event } => self.on_pane(tab, generation, event),
            AppEvent::Signal(signal) => self.on_signal(signal),
            AppEvent::Job { id, agent, code, tail, limit } => self.on_job(&id, &agent, code, tail, limit),
        }
    }

    /// Runs whatever is due at `now`. Returns true when the screen changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending).into_iter().partition(|p| p.due <= now);
        self.pending = later;
        for pending in due {
            let Some(tab) = self.tabs.get(pending.tab) else { continue };
            if tab.generation != pending.generation {
                continue;
            }
            if let Some(pane) = &tab.pane {
                pane.resume();
            }
        }
        if self.notice.as_ref().is_some_and(|n| n.until <= now) {
            self.notice = None;
            changed = true;
        }
        if self.quit_armed_until.is_some_and(|until| until <= now) {
            self.quit_armed_until = None;
        }
        let bar = self.bar_has_cursor(now);
        if bar != self.bar_had_cursor {
            self.bar_had_cursor = bar;
            changed = true;
        }
        changed |= self.drive(now);
        changed |= self.check_plan(now);
        changed |= self.check_quota(now);
        changed |= self.run_due_loops(now);
        changed |= self.note_tabs(now);
        changed
    }

    /// Keeps the marks on the tab line true: which agents out of view are
    /// at work, which have finished, which are asking something.
    fn note_tabs(&mut self, now: Instant) -> bool {
        let working_for = self.timing.working_for;
        let active = self.active;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let working = tab.running() && tab.used && tab.talk.working(now, working_for);
            if tab.was_working && !working && index != active {
                tab.finished_unseen = true;
            }
            tab.was_working = working;
        }
        let mut changed = false;
        for index in 0..self.tabs.len() {
            let note = self.tab_note(index, now);
            if self.tabs[index].note != note {
                self.tabs[index].note = note;
                changed = true;
            }
        }
        changed
    }

    /// What the tab line says about an agent that is not on screen.
    fn tab_note(&self, index: usize, now: Instant) -> TabNote {
        let Some(tab) = self.tabs.get(index).filter(|tab| tab.running() && index != self.active) else {
            return TabNote::Quiet;
        };
        if readable(tab.spec.kind()) && self.asking_at_tab(tab).is_some_and(|at| now >= at) {
            TabNote::Asking
        } else if tab.was_working {
            TabNote::Working
        } else if tab.finished_unseen {
            TabNote::Finished
        } else {
            TabNote::Quiet
        }
    }

    /// When `tick` next has something to do.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.pending
            .iter()
            .map(|p| p.due)
            .chain(self.notice.as_ref().map(|n| n.until))
            .chain(self.quit_armed_until)
            // While alb is typing for the user or watching a plan, look
            // again every tenth of a second.
            .chain(self.is_driving().then(|| Instant::now() + Duration::from_millis(100)))
            // A handoff counting down: wake to redraw the seconds, and no
            // later than the moment it is due.
            .chain(self.handoff.as_ref().map(|handoff| handoff.due.min(Instant::now() + Duration::from_millis(250))))
            .chain(self.jobs.iter().filter(|job| !job.running).map(|job| job.next))
            // A screen without an input box that is about to count as a
            // question: the keys change hands then.
            .chain(self.asking_at().filter(|at| self.auto_tab() && *at > Instant::now()))
            // The same for an agent out of view: its tab says it is asking.
            .chain(
                self.tabs
                    .iter()
                    .filter(|tab| tab.running() && tab.note != TabNote::Asking && readable(tab.spec.kind()))
                    .filter_map(|tab| self.asking_at_tab(tab))
                    .filter(|at| *at > Instant::now()),
            )
            // An agent out of view that is at work: the moment its work
            // counts as done if it stays silent, when its tab says so.
            .chain(
                self.tabs
                    .iter()
                    .enumerate()
                    .filter(|(index, tab)| *index != self.active && tab.was_working)
                    .filter_map(|(_, tab)| tab.talk.working_until(self.timing.working_for)),
            )
            // An agent coming back from a limit.
            .chain(
                self.quotas
                    .next_return(epoch_now())
                    .map(|at| Instant::now() + Duration::from_secs(at.saturating_sub(epoch_now()) + 1)),
            )
            .min()
    }

    pub fn view(&self) -> View<'_> {
        let now = epoch_now();
        // One figure per subscription: how full its fullest window is. One
        // that is refused until a reset is full, whatever its figures said.
        let figure = |key: &str, label: String, kind: AgentKind| {
            let standing = self.quotas.standing(key, now);
            let used = match standing {
                Standing::Out => 100,
                Standing::Fine | Standing::Early => self.quotas.used_percent(key, now)?,
            };
            Some(Usage { kind, label, used, standing })
        };
        let mut usage: Vec<Usage> = Vec::new();
        let mut on_screen: Vec<Usage> = Vec::new();
        for (index, tab) in self.tabs.iter().enumerate() {
            let before = usage.len();
            let (name, kind) = (&tab.spec.name, tab.spec.kind());
            usage.extend(figure(name, name.clone(), kind));
            let mut shown_already: Vec<(u8, Standing)> = Vec::new();
            for family in self.quotas.families(name) {
                // Families that share one allowance report the same figure.
                if let Some(item) = figure(&format!("{name}:{family}"), format!("{name} {family}"), kind)
                    && !shown_already.contains(&(item.used, item.standing))
                {
                    shown_already.push((item.used, item.standing));
                    usage.push(item);
                }
            }
            if index == self.active {
                on_screen = usage[before..].to_vec();
            }
        }
        // Every subscription when there is room for that, else the one in use.
        let mut usage = vec![usage, on_screen];
        usage.retain(|wording| !wording.is_empty());
        usage.dedup();
        let instant = Instant::now();
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| TabView {
                name: match &tab.model {
                    Some(model) => format!("{}·{model}", tab.spec.name),
                    None => tab.spec.name.clone(),
                },
                agent: tab.spec.name.clone(),
                kind: tab.spec.kind(),
                mark: if i == self.active { TabMark::Active } else { TabMark::Idle },
                running: tab.running(),
                attention: tab.attention,
                health: self.tab_health(tab, now),
                note: self.tab_note(i, instant),
            })
            .collect();

        let Some(tab) = self.tabs.get(self.active) else {
            return View {
                tabs,
                body: Body::Message("no agents are configured".into()),
                selection: None,
                prompt: &self.prompt,
                prompt_focused: self.focus == Focus::Prompt,
                status: String::new(),
                status_is_notice: false,
                hint: String::new(),
                usage,
                light: self.light_host(),
                placeholder: String::new(),
            };
        };
        let name = &tab.spec.name;

        let auto = self.auto_tab();
        let bar_has_cursor = self.bar_has_cursor(instant);
        let plan_waits = self.plan_question().is_some();
        let plan_question = self.handoff_notice().or_else(|| self.plan_question());
        let asking = plan_question.is_some();
        // While a name is typed after a slash or an at sign, the bottom
        // line lists what there is to choose from.
        let choices = match &self.slash {
            Some(slash) => Some(self.slash_hint(slash)),
            None if self.focus == Focus::Prompt => self.prompt.naming().and_then(|word| self.naming_hint(word)),
            None => None,
        };
        // With a message in the bar, the line says what Enter will do with
        // it. The last choice, shown otherwise, is about a message long sent.
        let preview = if bar_has_cursor && self.panel.is_none() { self.preview() } else { None };
        let (status, status_is_notice) = match (&self.notice, plan_question, &tab.state) {
            (_, Some(question), _) if self.handoff.is_some() => (question, true),
            (Some(notice), ..) => (notice.text.clone(), true),
            (None, Some(question), _) => (question, true),
            (None, None, _) if choices.is_some() => (choices.unwrap_or_default(), false),
            (None, None, _) if preview.is_some() => (preview.unwrap_or_default(), false),
            (None, None, TabState::Running) => match (tab.emu.scrollback_offset(), &tab.why) {
                (0, Some(why)) => (format!("› {why}"), false),
                // Nothing sent yet: what the bar understands besides a message.
                (0, None) if auto => ("› / commands · @ an agent or model · ↑ earlier messages".to_string(), false),
                (0, None) => (format!("› {name} · your pick (ctrl+\\ lets alb choose)"), false),
                (back, _) => (format!("↑ {back} lines back · shift+pgdn or any key returns"), false),
            },
            (None, None, TabState::Exited(code)) => {
                (format!("{name} exited (code {code}) · Enter starts it again"), true)
            }
            (None, None, TabState::Failed(_)) => (format!("{name} could not start · Enter tries again"), true),
            (None, None, TabState::NotStarted) => (format!("{name} is not started · Enter starts it"), false),
        };
        let hint = match (self.focus, asking, auto) {
            (Focus::Agent, false, true) => "ctrl+\\ back to alb".to_string(),
            (Focus::Agent, false, false) => "ctrl+\\ alb prompt".to_string(),
            (Focus::Agent, true, _) => "ctrl+\\ to answer".to_string(),
            (Focus::Prompt, true, true) => "enter build · esc stop".to_string(),
            (Focus::Prompt, true, false) => "enter build · n stop · e edit".to_string(),
            (Focus::Prompt, false, true) => format!("/help · ctrl+\\ straight to {name}"),
            (Focus::Prompt, false, false) => "enter send · tab next agent · esc back".to_string(),
        };
        // A page of alb's own is up. The next key is for the page.
        let page_scrolls = self.panel.map(|panel| self.panel_view(panel).1 > 0);
        let hint = if page_scrolls.is_some() { String::new() } else { hint };
        // What an empty prompt bar says: where typing goes right now.
        // A message alb has not typed into the agent yet: it is on its way.
        // Once Enter is pressed alb only looks at the box again.
        let typing = tab.steps.front().is_some_and(|step| !matches!(step, Step::Taken(..)));
        let on_its_way = tab.task_text.as_deref().filter(|text| typing && !text.is_empty());
        let placeholder = match (auto, self.focus) {
            _ if page_scrolls == Some(true) => "↑ ↓ scroll · any other key closes this page".to_string(),
            _ if page_scrolls == Some(false) => "any key closes this page".to_string(),
            (true, Focus::Prompt) if !bar_has_cursor => format!("{name} is asking · your keys go to it"),
            (true, Focus::Prompt) if plan_waits => "type what to change in the plan".to_string(),
            (true, Focus::Prompt) if on_its_way.is_some() => {
                let text: String = on_its_way.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
                let short: String = text.chars().take(48).collect();
                let cut = if short.len() < text.len() { "…" } else { "" };
                format!("→ {name}: {short}{cut} · waiting for its input box")
            }
            (true, Focus::Prompt) => "type a message · alb picks the agent and model".to_string(),
            (true, Focus::Agent) if self.slash.is_some() => {
                format!("↑ {name}'s own commands · Enter runs one · Esc cancels")
            }
            (true, Focus::Agent) => format!("typing goes straight to {name} · Enter or ctrl+\\ returns to alb"),
            (false, Focus::Agent) => "ctrl+\\ to type a new task".to_string(),
            (false, Focus::Prompt) => String::new(),
        };
        let body = match (&tab.state, self.panel) {
            (_, Some(panel)) => Body::Panel(self.panel_view(panel).0),
            (TabState::Failed(reason), None) => Body::Message(format!(
                "{name} could not start\n{reason}\n\nCheck that it is installed and on your PATH,\nor change its command in ~/.alb/config.toml"
            )),
            _ => Body::Screen(tab.emu.screen()),
        };

        View {
            tabs,
            body,
            selection: self.selection,
            prompt: &self.prompt,
            prompt_focused: bar_has_cursor,
            status,
            status_is_notice,
            hint,
            usage,
            light: self.light_host(),
            placeholder,
        }
    }

    /// True when the terminal alb runs in has a light background.
    fn light_host(&self) -> bool {
        // How bright the background looks, out of 255.
        let bright =
            |(r, g, b): (u8, u8, u8)| (2126 * u32::from(r) + 7152 * u32::from(g) + 722 * u32::from(b)) / 10_000;
        self.colors.bg.is_some_and(|background| bright(background) > 140)
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let drawn = ui::draw(frame, &self.view());
        self.tab_hitboxes = drawn.tab_hitboxes;
        self.prompt_area = drawn.areas.prompt;
        self.sync_host_chrome();
    }

    // ---- pages of alb's own ------------------------------------------------

    /// The lines of a page that are on screen, and how many lines it can
    /// be scrolled down at most.
    fn panel_view(&self, panel: Panel) -> (Vec<String>, usize) {
        let lines = match panel {
            Panel::Usage => self.usage_report(epoch_now()),
            Panel::Loops => self.loops_report(),
            Panel::Help => self.help_report(),
        };
        let room = usize::from(self.pane_size().0);
        let furthest = lines.len().saturating_sub(room);
        let top = self.panel_scroll.min(furthest);
        let mut shown: Vec<String> = lines.into_iter().skip(top).take(room).collect();
        if top < furthest
            && let Some(last) = shown.last_mut()
        {
            *last = "↓ more · the arrows and the wheel scroll · any other key closes".to_string();
        }
        (shown, furthest)
    }

    fn open_panel(&mut self, panel: Panel) {
        self.panel = Some(panel);
        self.panel_scroll = 0;
    }

    /// Scrolls the page on screen by `lines`; a negative number goes back up.
    fn scroll_panel(&mut self, lines: isize) {
        let Some(panel) = self.panel else { return };
        let furthest = self.panel_view(panel).1;
        let from = self.panel_scroll.min(furthest) as isize;
        self.panel_scroll = from.saturating_add(lines).clamp(0, furthest as isize) as usize;
    }

    /// Keys and commands, short enough for a screen of 24 rows. A taller
    /// screen gets an empty line between the parts.
    fn help_report(&self) -> Vec<String> {
        let send: &[(&str, &str)] = if self.cfg.auto {
            &[
                ("type, Enter", "alb picks the agent and model, shown as you type"),
                ("@codex fix the test", "one task for that agent or model · tab completes"),
                ("/pin · /unpin", "stay with one agent · let alb choose again"),
                ("/loop every 10m: …", "repeat a task in the background · /loops lists them"),
                ("shift+enter", "a new line (also alt+enter and ctrl+j)"),
                ("↑ ↓", "your earlier messages"),
            ]
        } else {
            &[
                ("ctrl+\\", "to alb's prompt bar and back"),
                ("type there, Enter", "alb picks the agent and model, shown as you type"),
                ("@codex fix the test", "one task for that agent or model · tab completes"),
                ("/pin · /unpin", "stay with one agent · let alb choose again"),
                ("/loop every 10m: …", "repeat a task in the background · /loops lists them"),
                ("↑ ↓ · shift+enter", "earlier messages · a new line"),
            ]
        };
        let agent: &[(&str, &str)] = if self.cfg.auto {
            &[
                ("/ · !ls", "its own menu of commands · a line for its shell"),
                ("ctrl+\\", "type one message straight into it"),
                ("esc, shift+tab, ← →", "go to it, as in the CLI itself"),
            ]
        } else {
            &[("typing", "goes straight to it"), ("tab in the empty bar", "the next agent")]
        };
        let around: &[(&str, &str)] = &[
            ("shift+← shift+→", "the tab to the left or right (or click it)"),
            ("alt+1 to 9, /tab", "jump to a tab"),
            ("shift+pgup, pgdn", "scroll, and so does the mouse wheel"),
            ("/usage, ctrl+u", "what is used, where it is heading, who gets a new task"),
            ("● ○ ↻ ? ✓", "on screen, not, working, asking you, finished"),
            ("◐ ✗", "out of quota, needs a login"),
            ("/mouse · /restart", "mouse on or off · start this tab's agent again"),
            ("/quit, ctrl+c twice", "leave alb"),
        ];
        let parts = [("Send a message", send), ("The agent on screen", agent), ("Look around", around)];
        // The bar says how the page is closed, so no line is spent on it:
        // as it is, the page just fits a terminal of 24 rows.
        let rows: usize = 1 + parts.iter().map(|(_, rows)| 1 + rows.len()).sum::<usize>();
        let roomy = usize::from(self.pane_size().0) >= rows + parts.len();
        let mut lines = vec![concat!("alb ", env!("CARGO_PKG_VERSION"), " · keys and commands").to_string()];
        for (title, rows) in parts {
            if roomy {
                lines.push(String::new());
            }
            lines.push(title.to_string());
            lines.extend(rows.iter().map(|(keys, what)| format!("  {keys:<22}{what}")));
        }
        lines
    }

    /// What the bottom line says while the first word of a message is
    /// typed in the bar and begins with a slash or an at sign.
    fn naming_hint(&self, word: &str) -> Option<String> {
        let name = &self.tabs.get(self.active)?.spec.name;
        if word.starts_with('/') {
            if let Some((command, what)) = COMMANDS.iter().find(|(command, _)| *command == word) {
                return Some(format!("{command}: {what}"));
            }
            let own: Vec<&str> = COMMANDS.iter().map(|(command, _)| *command).filter(|c| c.starts_with(word)).collect();
            return Some(if own.is_empty() {
                format!("{word} goes to {name} as its own command")
            } else {
                format!("alb's own: {} · anything else goes to {name}", own.join(" "))
            });
        }
        let typed = word.strip_prefix('@')?.to_lowercase();
        let (agents, models) = self.names();
        if agents.contains(&typed) {
            return Some(format!("@{typed} <task> sends one task to {typed} · Enter alone shows its tab"));
        }
        if models.contains(&typed) {
            return Some(format!("@{typed} <task> runs one task on {typed}"));
        }
        let list = |names: &[String]| {
            names.iter().filter(|name| name.starts_with(&typed)).map(|name| format!("@{name}")).collect::<Vec<_>>()
        };
        match (list(&agents), list(&models)) {
            (agents, models) if agents.is_empty() && models.is_empty() => None,
            (agents, models) if models.is_empty() => Some(format!("agents: {} · tab completes", agents.join(" "))),
            (agents, models) if agents.is_empty() => Some(format!("models: {} · tab completes", models.join(" "))),
            (agents, models) => {
                Some(format!("agents: {} · models: {} · tab completes", agents.join(" "), models.join(" ")))
            }
        }
    }

    /// The same while a command is typed straight into the agent.
    fn slash_hint(&self, slash: &Slash) -> String {
        let name = self.tabs.get(self.active).map_or("the agent", |tab| tab.spec.name.as_str());
        let typed = slash.typed.as_str();
        if !slash.known {
            return format!("{name}'s own command · Enter runs it there · ctrl+\\ back to alb");
        }
        if self.is_own(typed) {
            let command = typed.split_whitespace().next().unwrap_or(typed);
            return format!("Enter runs alb's {command} · tab first for {name}'s own");
        }
        let own: Vec<&str> = if typed.contains(char::is_whitespace) {
            Vec::new()
        } else {
            COMMANDS.iter().map(|(command, _)| *command).filter(|c| c.starts_with(typed)).collect()
        };
        match own.len() {
            0 => format!("{name}'s own command · Enter runs it there · Esc cancels"),
            all if all == COMMANDS.len() => format!("alb's own: {}", own.join(" ")),
            _ => format!("alb's own: {} · the rest are {name}'s", own.join(" ")),
        }
    }

    /// The agents' names and the model names that can follow an at sign.
    fn names(&self) -> (Vec<String>, Vec<String>) {
        let agents: Vec<String> = self.tabs.iter().map(|tab| tab.spec.name.clone()).collect();
        let models = self.router.model_aliases(&agents);
        (agents, models)
    }

    /// True when a line is one of alb's own commands.
    fn is_own(&self, line: &str) -> bool {
        let (agents, models) = self.names();
        is_own_command(line, &agents, &models)
    }

    /// Columns the prompt bar has for the message.
    fn bar_width(&self) -> usize {
        ui::prompt_text_width(self.size.0)
    }

    /// Keeps the outer terminal's window title and cursor shape in step with
    /// the agent on screen.
    fn sync_host_chrome(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };

        let agent_title: String = tab.emu.title().unwrap_or("").chars().filter(|c| !c.is_control()).collect();
        let title = if agent_title.is_empty() {
            format!("alb · {}", tab.spec.name)
        } else {
            format!("{agent_title} · alb · {}", tab.spec.name)
        };
        if title != self.host_title {
            self.host_out.extend_from_slice(format!("\x1b]2;{title}\x07").as_bytes());
            self.host_title = title;
        }

        let style = if self.bar_has_cursor(Instant::now()) {
            vt100::CursorStyle::Default
        } else {
            tab.emu.screen().cursor_style()
        };
        if style != self.host_cursor_style {
            let code = match style {
                vt100::CursorStyle::Default => 0,
                vt100::CursorStyle::BlinkBlock => 1,
                vt100::CursorStyle::SteadyBlock => 2,
                vt100::CursorStyle::BlinkUnderline => 3,
                vt100::CursorStyle::SteadyUnderline => 4,
                vt100::CursorStyle::BlinkVerticalBar => 5,
                vt100::CursorStyle::SteadyVerticalBar => 6,
            };
            self.host_out.extend_from_slice(format!("\x1b[{code} q").as_bytes());
            self.host_cursor_style = style;
        }
    }

    pub fn should_quit(&self) -> bool {
        self.should_quit
    }

    /// Bytes for the terminal alb runs in: clipboard, notifications, title.
    pub fn take_host_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.host_out)
    }

    /// Text the user just selected, to be put on the system clipboard.
    pub fn take_copied(&mut self) -> Option<String> {
        self.copied.take()
    }

    /// The agent on screen is mid-redraw; drawing now would show half a frame.
    pub fn holding_frame(&self) -> bool {
        self.tabs.get(self.active).is_some_and(|tab| tab.emu.in_sync_update(SYNC_PATIENCE))
    }

    pub fn mouse_enabled(&self) -> bool {
        self.mouse
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    pub fn prompt_text(&self) -> &str {
        self.prompt.text()
    }

    pub fn is_running(&self, tab: usize) -> bool {
        self.tabs.get(tab).is_some_and(Tab::running)
    }

    /// The text on a tab's screen, as the user would read it.
    pub fn screen_text(&self, tab: usize) -> String {
        self.tabs.get(tab).map(|t| t.emu.screen().contents()).unwrap_or_default()
    }

    pub fn scrollback_offset(&self, tab: usize) -> usize {
        self.tabs.get(tab).map_or(0, |t| t.emu.scrollback_offset())
    }

    // ---- where typing goes -----------------------------------------------

    /// Typing goes through alb for the agent on screen: the config says so
    /// and alb can tell this agent's input box from its questions.
    fn auto_tab(&self) -> bool {
        self.cfg.auto && self.tabs.get(self.active).is_some_and(|tab| readable(tab.spec.kind()))
    }

    /// Where typing goes when nothing else is going on.
    fn home(&self) -> Focus {
        if self.auto_tab() { Focus::Prompt } else { Focus::Agent }
    }

    /// The moment from which the agent on screen counts as asking the user
    /// something: it has drawn, and its input box is not there.
    fn asking_at(&self) -> Option<Instant> {
        self.asking_at_tab(self.tabs.get(self.active)?)
    }

    /// The same for any tab.
    fn asking_at_tab(&self, tab: &Tab) -> Option<Instant> {
        if !tab.running() {
            return None;
        }
        let gone = tab.box_gone_since? + self.timing.ask_settle;
        if tab.seen_ready {
            Some(gone)
        } else {
            // Not up yet. A program that is starting keeps drawing; one
            // that asks "trust this folder?" stands still.
            Some(gone.max(tab.last_output? + self.timing.ask_stuck))
        }
    }

    fn asking(&self, now: Instant) -> bool {
        self.auto_tab() && self.asking_at().is_some_and(|at| now >= at)
    }

    fn plan_waits(&self) -> bool {
        self.plan.as_ref().is_some_and(|plan| plan.finished.is_some())
    }

    /// True when what is typed lands in the prompt bar. In auto mode a
    /// question from the agent takes the keys, unless a message has been
    /// begun in the bar: a draft is never split in two.
    fn bar_has_cursor(&self, now: Instant) -> bool {
        self.focus == Focus::Prompt && !(self.prompt.is_empty() && !self.plan_waits() && self.asking(now))
    }

    /// In auto mode, with the bar as the place to type: whether this key
    /// is for the agent on screen all the same. Text is for the bar; keys
    /// the bar has no use for keep the meaning they have in the CLI, so
    /// Esc interrupts and shift+tab changes its mode as always.
    fn key_is_for_agent(&self, key: &KeyEvent, now: Instant) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let empty = self.prompt.is_empty();
        if self.plan_waits() && !ctrl && matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
            return false;
        }
        if !self.bar_has_cursor(now) {
            return true;
        }
        match key.code {
            KeyCode::Char(_) if !ctrl && !alt => false,
            // Quit, the usage panel, clearing the line.
            KeyCode::Char('c' | 'd' | 'u') if ctrl => false,
            // Earlier messages come back into the bar. The CLI's own
            // history would land in its input box, where the next message
            // alb types would be added to it. The exception is a list of
            // the agent's that the arrows are already walking.
            KeyCode::Up if key.modifiers.is_empty() => empty && !self.history.browsing() && self.arrows_with_agent(now),
            KeyCode::Down if key.modifiers.is_empty() && (!empty || self.history.browsing() || self.history_left) => {
                false
            }
            // Finishing a name typed after a slash or an at sign.
            KeyCode::Tab if key.modifiers.is_empty() && !self.completions().is_empty() => false,
            _ if empty => true,
            // A new line in the message.
            KeyCode::Char('j') if ctrl => false,
            KeyCode::Enter
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End => false,
            KeyCode::Char('a' | 'e' | 'k' | 'w') if ctrl => false,
            _ => true,
        }
    }

    /// True while the arrow keys are walking something of the agent's: one
    /// of them went to it a moment ago and no other key was pressed since.
    fn arrows_with_agent(&self, now: Instant) -> bool {
        self.agent_arrow_at.is_some_and(|at| now.saturating_duration_since(at) < self.timing.arrows_stay)
    }

    // ---- agents ----------------------------------------------------------

    /// Rows and columns an agent's screen gets.
    fn pane_size(&self) -> (u16, u16) {
        let pane = ui::layout(Rect::new(0, 0, self.size.0, self.size.1)).pane;
        (pane.height.max(1), pane.width.max(1))
    }

    /// Starts the agent's program in a new session, replacing a running one.
    fn start(&mut self, index: usize) {
        self.launch(index, false);
    }

    /// Starts the agent's program. With `resume` it carries on the session
    /// it was in, which is how Claude Code changes model without losing the
    /// conversation: its own /model command would also rewrite the user's
    /// saved default and asks for confirmation.
    fn launch(&mut self, index: usize, resume: bool) {
        let (rows, cols) = self.pane_size();
        let tx = self.tx.clone();
        let tab = &mut self.tabs[index];
        tab.generation += 1;
        tab.emu = Emulator::new(rows, cols, self.cfg.scrollback, self.colors);
        tab.attention = false;
        // Whatever was queued for the old process is not for the new one.
        tab.steps.clear();
        tab.not_before = None;
        tab.pasted = None;
        tab.box_lost = false;
        tab.unsent = false;
        tab.ready_since = None;
        tab.last_output = None;
        tab.box_gone_since = None;
        tab.seen_ready = false;
        tab.notice_seen = None;

        let generation = tab.generation;
        let resume_id = if resume { tab.session_id.clone() } else { None };
        if resume_id.is_none() {
            tab.used = false;
            tab.talk = Talk::default();
        }
        let mut args = tab.spec.args.clone();
        if args.iter().any(|arg| arg == "--model" || arg == "-m") {
            // The user's own config names a model; alb does not know which
            // one is in effect and does not add a second flag.
            tab.model = None;
        } else if let Some(model) = &tab.model {
            let flag = match tab.spec.kind() {
                AgentKind::Claude | AgentKind::Agy => Some("--model"),
                AgentKind::Codex | AgentKind::Gemini => Some("-m"),
                AgentKind::Other => None,
            };
            if let Some(flag) = flag {
                args.extend([flag.to_string(), model.clone()]);
            }
        }
        if let Some(id) = &resume_id {
            args.extend(["--resume".to_string(), id.clone()]);
        }
        let extra = self.watch.as_ref().map(|w| w.agent_starting(&tab.spec, resume_id.as_deref())).unwrap_or_default();
        if resume_id.is_none() {
            tab.session_id =
                extra.iter().position(|arg| arg == "--session-id").and_then(|at| extra.get(at + 1)).cloned();
        }
        args.extend(extra);
        let spec = SpawnSpec {
            command: tab.spec.command.clone(),
            args,
            cwd: Some(self.cwd.clone()),
            env: tab.spec.env.clone(),
        };
        let spawned = Pane::spawn(&spec, rows, cols, move |event| {
            // A send error means alb is shutting down.
            let _ = tx.send(AppEvent::Pane { tab: index, generation, event });
        });
        match spawned {
            Ok(pane) => {
                tab.pane = Some(pane);
                tab.state = TabState::Running;
            }
            Err(error) => {
                tab.pane = None;
                tab.state = TabState::Failed(format!("{error:#}"));
            }
        }
    }

    fn show_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if index != self.active {
            // A command half typed into the agent on screen is taken back.
            self.cancel_slash();
            self.agent_arrow_at = None;
            // Whether the agent being left is at work is looked at afresh:
            // what it finished in plain sight is no news later.
            let (now, working_for) = (Instant::now(), self.timing.working_for);
            if let Some(left) = self.tabs.get_mut(self.active) {
                left.was_working = left.running() && left.used && left.talk.working(now, working_for);
            }
            self.report_focus(self.active, false);
            self.active = index;
            self.selection = None;
            self.selecting = false;
            self.report_focus(index, true);
        }
        self.tabs[index].attention = false;
        self.tabs[index].finished_unseen = false;
        if matches!(self.tabs[index].state, TabState::NotStarted) {
            self.start(index);
        }
        // Each tab has its own place to type. A message already begun in
        // the bar stays where it is.
        if self.cfg.auto && self.prompt.is_empty() {
            self.focus = self.home();
        }
    }

    fn cycle_tab(&mut self, step: isize) {
        let count = self.tabs.len() as isize;
        if count > 0 {
            self.show_tab((self.active as isize + step).rem_euclid(count) as usize);
        }
    }

    /// Tells an agent that asked for it whether its terminal has focus.
    fn report_focus(&self, index: usize, gained: bool) {
        if let Some(tab) = self.tabs.get(index)
            && tab.running()
            && tab.emu.wants_focus_events()
        {
            tab.write(if gained { b"\x1b[I".to_vec() } else { b"\x1b[O".to_vec() });
        }
    }

    fn on_pane(&mut self, index: usize, generation: u64, event: PaneEvent) {
        let on_screen = index == self.active;
        let Some(tab) = self.tabs.get_mut(index) else { return };
        if tab.generation != generation {
            return;
        }
        match event {
            PaneEvent::Output(bytes) => {
                if let Some(dir) = &self.trace_dir {
                    trace(dir, &tab.spec.name, &bytes);
                }
                tab.emu.feed(&bytes);
                let now = Instant::now();
                tab.last_output = Some(now);
                tab.talk.drew(now, self.timing.working_for);
                let kind = tab.spec.kind();
                if readable(kind) {
                    if input_ready(kind, tab.emu.screen()) {
                        tab.box_gone_since = None;
                        tab.seen_ready = true;
                    } else {
                        tab.box_gone_since.get_or_insert(now);
                    }
                }
                let replies = tab.emu.take_replies();
                tab.write(replies);
                let for_host = tab.emu.take_host_output();
                if tab.emu.take_bell() || !for_host.is_empty() {
                    tab.attention = !on_screen;
                }
                self.host_out.extend_from_slice(&for_host);
                // agy and gemini say "limit reached" only on screen.
                let name = tab.spec.name.clone();
                let seen = screen_signal(tab.spec.kind(), &name, tab.emu.screen(), epoch_now());
                if let Some((signal, line)) = seen
                    && tab.notice_seen.as_ref() != Some(&line)
                {
                    tab.notice_seen = Some(line);
                    self.on_signal(signal);
                }
            }
            PaneEvent::Exited { code } => {
                tab.pane = None;
                tab.state = TabState::Exited(code);
                if on_screen && self.slash.take().is_some() {
                    self.focus = Focus::Prompt;
                }
            }
        }
    }

    fn on_resize(&mut self, cols: u16, rows: u16) {
        self.size = (cols, rows);
        self.selection = None;
        let (rows, cols) = self.pane_size();
        for tab in &mut self.tabs {
            tab.emu.resize(rows, cols);
            if let Some(pane) = &tab.pane {
                // A failed resize leaves the old size; the next one retries.
                let _ = pane.resize(rows, cols);
            }
        }
    }

    // ---- keyboard --------------------------------------------------------

    fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        self.selection = None;
        let quit_was_armed = self.quit_armed_until.take();

        // A page of alb's own is up. The arrows scroll one that is taller
        // than the screen; any other key puts it away, and that is all
        // the key does.
        if let Some(panel) = self.panel {
            let page = isize::try_from(self.pane_size().0.max(2) - 1).unwrap_or(1);
            let lines = match key.code {
                KeyCode::Up => Some(-1),
                KeyCode::Down => Some(1),
                KeyCode::PageUp => Some(-page),
                KeyCode::PageDown => Some(page),
                KeyCode::Home => Some(isize::MIN),
                KeyCode::End => Some(isize::MAX),
                _ => None,
            };
            match lines {
                Some(lines) if self.panel_view(panel).1 > 0 => self.scroll_panel(lines),
                _ => self.panel = None,
            }
            return;
        }

        // While a handoff is counting down, Esc belongs to alb.
        if key.code == KeyCode::Esc
            && let Some(handoff) = self.handoff.take()
        {
            let from = self.tabs.get(handoff.from).map_or(String::new(), |tab| tab.spec.name.clone());
            self.notify(format!("handoff cancelled · the task stays with {from}"), Duration::from_secs(6));
            return;
        }

        if let Some(hotkey) = hotkey(&key, self.tabs.len()) {
            match hotkey {
                // Out of a command begun with a slash, it takes that back.
                Hotkey::TogglePrompt if self.slash.is_some() => self.cancel_slash(),
                Hotkey::TogglePrompt => {
                    self.focus = match self.focus {
                        Focus::Agent => Focus::Prompt,
                        Focus::Prompt => Focus::Agent,
                    };
                }
                Hotkey::Tab(index) => self.show_tab(index),
                Hotkey::Cycle(step) => self.cycle_tab(step),
                Hotkey::Scroll(pages) => self.page(pages),
            }
            return;
        }
        let auto = self.auto_tab();
        // A slash in the empty bar is the start of one of the CLI's own
        // commands. The keys go straight to the agent from here, so its
        // menu comes up and lists them, as it does without alb.
        if auto && self.slash_may_start(&key, Instant::now()) {
            self.slash = Some(Slash { typed: String::new(), known: true });
            self.focus = Focus::Agent;
            self.notice = None;
        }
        if self.slash.is_some() && self.slash_key(&key) {
            return;
        }
        let now = Instant::now();
        let arrow = key.modifiers.is_empty()
            && matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right);
        if !arrow {
            // Any other key ends a walk through a list, alb's or the agent's.
            self.agent_arrow_at = None;
            self.history_left = false;
        }
        // ctrl+c twice means "get me out". While one of the CLIs has the
        // keys, its own answer to the second press is to exit, which
        // leaves alb open on a dead tab. So the first press goes to the
        // CLI as always, and a second one right after it is alb's.
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let with_agent = self.focus == Focus::Agent || self.key_is_for_agent(&key, now);
        if auto && with_agent && ctrl && matches!(key.code, KeyCode::Char('c' | 'd')) {
            if quit_was_armed.is_some() {
                self.should_quit = true;
                return;
            }
            let wait = Duration::from_secs(3);
            self.quit_armed_until = Some(Instant::now() + wait);
            self.notify("press ctrl+c again to quit alb and close its agents", wait);
        }
        match self.focus {
            Focus::Agent => {
                self.key_to_agent(key);
                // ctrl+\ in auto mode is for one message typed straight
                // into the agent. After it, typing goes through alb again.
                if auto && key.code == KeyCode::Enter && key.modifiers.is_empty() {
                    self.focus = Focus::Prompt;
                    self.slash = None;
                }
            }
            Focus::Prompt if auto && self.key_is_for_agent(&key, now) => {
                if arrow {
                    self.agent_arrow_at = Some(now);
                }
                self.key_to_agent(key);
            }
            Focus::Prompt => {
                self.agent_arrow_at = None;
                self.key_to_prompt(key, quit_was_armed.is_some());
            }
        }
    }

    /// True when this key is a slash that begins a command of the CLI's
    /// own: typed into the empty bar, with the agent at its input box and
    /// nothing of alb's on the way to it.
    fn slash_may_start(&self, key: &KeyEvent, now: Instant) -> bool {
        key.code == KeyCode::Char('/')
            && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && self.slash.is_none()
            && self.focus == Focus::Prompt
            && self.prompt.is_empty()
            && self.bar_has_cursor(now)
            && !self.plan_waits()
            && self.handoff.is_none()
            && self.tabs.get(self.active).is_some_and(|tab| {
                tab.running() && tab.steps.is_empty() && input_ready(tab.spec.kind(), tab.emu.screen())
            })
    }

    /// A key pressed while a command is typed straight into the agent.
    /// Returns true when alb has dealt with it and the agent must not get
    /// it. alb follows what is typed for two reasons: to take it back out
    /// of the agent's input box on Esc, and to run the command itself when
    /// it turns out to be one of alb's own.
    fn slash_key(&mut self, key: &KeyEvent) -> bool {
        let Some(slash) = self.slash.as_mut() else { return false };
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char(c) if plain => {
                slash.typed.push(c);
                if slash.known && slash.typed != "/" && !is_cli_command(&slash.typed) {
                    // A second slash in the word: this is a file path, the
                    // start of a message for alb to route. What the agent
                    // has of it comes back to the bar.
                    let line = slash.typed.clone();
                    slash.typed.pop();
                    self.cancel_slash();
                    self.prompt.set(&line);
                    return true;
                }
                false
            }
            // ctrl+c clears what is being typed, as it does in the bar and
            // in the CLIs. When alb cannot clear it, the agent does.
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                if slash.known {
                    self.cancel_slash();
                } else {
                    // Passed on while the command still counts as being
                    // typed, so that it says nothing to the agent.
                    self.key_to_agent(*key);
                    self.slash = None;
                    self.focus = self.home();
                }
                true
            }
            KeyCode::Backspace if key.modifiers.is_empty() && slash.known => {
                slash.typed.pop();
                if slash.typed.is_empty() {
                    // The slash itself is gone: nothing was begun after all.
                    self.key_to_agent(*key);
                    self.slash = None;
                    self.focus = self.home();
                    return true;
                }
                false
            }
            KeyCode::Enter if key.modifiers.is_empty() && slash.known => {
                let line = slash.typed.clone();
                if self.is_own(&line) {
                    self.cancel_slash();
                    self.prompt.set(&line);
                    self.submit();
                    return true;
                }
                self.history.push(&line);
                false
            }
            KeyCode::Esc if slash.known => {
                self.cancel_slash();
                true
            }
            KeyCode::Esc => {
                // alb no longer knows what is in the agent's input box, so
                // it cannot empty it. The agent gets the Esc for its menu,
                // and the keys stay with it for whatever is left there.
                self.key_to_agent(*key);
                self.slash = None;
                true
            }
            KeyCode::Enter if key.modifiers.is_empty() => false,
            _ => {
                slash.known = false;
                false
            }
        }
    }

    /// Takes what was typed after a slash back out of the agent's input
    /// box, as far as alb knows it, and gives the keys back to the bar.
    fn cancel_slash(&mut self) {
        let Some(slash) = self.slash.take() else { return };
        self.focus = self.home();
        let Some(tab) = self.tabs.get(self.active).filter(|tab| tab.running()) else { return };
        let backspace = encode_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), KeyModes::default());
        if slash.known
            && let Some(backspace) = backspace
        {
            tab.write(backspace.repeat(slash.typed.chars().count()));
        }
    }

    fn key_to_agent(&mut self, key: KeyEvent) {
        let index = self.active;
        let Some(tab) = self.tabs.get_mut(index) else { return };
        if !tab.running() {
            if key.code == KeyCode::Enter {
                self.start(index);
            }
            return;
        }
        let modes = KeyModes { application_cursor: tab.emu.screen().application_cursor() };
        let Some(bytes) = encode_key(key, modes) else { return };
        self.last_agent_key = Some(Instant::now());
        // Keys the prompt bar passes on (Esc, arrows, shift+tab) say nothing
        // to the agent. Typing into it does, and so does Enter.
        // Nor does a command still being typed after a slash: it may be
        // taken back.
        if (self.focus == Focus::Agent && self.slash.is_none()) || key.code == KeyCode::Enter {
            tab.used = true;
            tab.talk.said(Instant::now());
        }
        tab.emu.scroll_to_bottom();
        let is_suspend_key = bytes == [0x1a];
        tab.write(bytes);
        if is_suspend_key {
            // A CLI that suspends itself on ctrl+z would stay frozen: there
            // is no shell in the pane to type "fg" into. Wake it up again.
            let generation = tab.generation;
            let now = Instant::now();
            for delay in [400, 1500] {
                self.pending.push(Pending { due: now + Duration::from_millis(delay), tab: index, generation });
            }
        }
    }

    fn key_to_prompt(&mut self, key: KeyEvent, quit_was_armed: bool) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // A finished plan is waiting for a yes or no. Only those keys count,
        // so a stray key press can never start a build.
        let plan_path = self.plan.as_ref().filter(|plan| plan.finished.is_some()).map(|p| p.path.clone());
        if !ctrl && plan_path.is_some() && self.auto_tab() {
            // Typing goes through alb, so letters are a message about the
            // plan. Enter on its own says yes, Esc says no.
            match key.code {
                KeyCode::Enter if self.prompt.is_empty() && key.modifiers.is_empty() => return self.approve_plan(),
                KeyCode::Esc => {
                    self.plan = None;
                    return self.notify("plan kept as a file · nothing was built", Duration::from_secs(5));
                }
                _ => {}
            }
        } else if !ctrl && let Some(path) = plan_path {
            match key.code {
                KeyCode::Enter => self.approve_plan(),
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.plan = None;
                    self.focus = self.home();
                    self.notify("plan kept as a file · nothing was built", Duration::from_secs(5));
                }
                KeyCode::Char('e') => {
                    let shown = self.show_path(&path);
                    self.notify(
                        format!("open {shown} in your editor, save it, then press Enter here"),
                        Duration::from_secs(8),
                    );
                }
                _ => {}
            }
            return;
        }

        // The arrows walk through earlier messages. Any other key means the
        // one on show is being edited or sent, and the walk is over.
        if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
            self.history.stop();
        }
        match key.code {
            // As in the CLIs: a new line in the message, not "send".
            KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => self.prompt.insert_char('\n'),
            KeyCode::Char('j') if ctrl => self.prompt.insert_char('\n'),
            KeyCode::Enter => self.submit(),
            KeyCode::Esc => self.focus = Focus::Agent,
            KeyCode::Up => self.bar_up(),
            KeyCode::Down => self.bar_down(),
            KeyCode::Tab if key.modifiers.is_empty() && self.complete_name() => {}
            KeyCode::Tab | KeyCode::BackTab => {
                let back = key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                self.cycle_tab(if back { -1 } else { 1 });
                if self.prompt.is_empty() {
                    self.focus = self.home();
                }
            }
            KeyCode::Char('c' | 'd') if ctrl && self.prompt.is_empty() => {
                if quit_was_armed {
                    self.should_quit = true;
                } else {
                    let wait = Duration::from_secs(3);
                    self.quit_armed_until = Some(Instant::now() + wait);
                    self.notify("press ctrl+c again to quit alb and close its agents", wait);
                }
            }
            KeyCode::Char('c') if ctrl => self.prompt.clear(),
            KeyCode::Char('d') if ctrl => self.prompt.delete(),
            KeyCode::Char('a') if ctrl => self.prompt.home(),
            KeyCode::Char('e') if ctrl => self.prompt.end(),
            // Clears the line when there is one; opens the dashboard when not.
            KeyCode::Char('u') if ctrl && self.prompt.is_empty() => self.open_panel(Panel::Usage),
            KeyCode::Char('u') if ctrl => self.prompt.kill_to_start(),
            KeyCode::Char('k') if ctrl => self.prompt.kill_to_end(),
            KeyCode::Char('w') if ctrl => self.prompt.delete_word_back(),
            KeyCode::Char(c) if !ctrl && !alt => self.prompt.insert_char(c),
            KeyCode::Backspace if alt || ctrl => self.prompt.delete_word_back(),
            KeyCode::Backspace => self.prompt.backspace(),
            KeyCode::Delete => self.prompt.delete(),
            KeyCode::Left => self.prompt.left(),
            KeyCode::Right => self.prompt.right(),
            KeyCode::Home => self.prompt.home(),
            KeyCode::End => self.prompt.end(),
            _ => {}
        }
        // A list of names to choose from is worth more than an old notice.
        if self.prompt.naming().is_some() && key.code != KeyCode::Enter {
            self.notice = None;
        }
    }

    /// The up arrow in the bar: a row up inside a message of several rows,
    /// and from its first row to the message sent before.
    fn bar_up(&mut self) {
        if self.prompt.up(self.bar_width()) {
            return;
        }
        let draft = self.prompt.text().to_string();
        match self.history.older(&draft).map(str::to_string) {
            Some(earlier) => self.prompt.set(&earlier),
            None if !self.history.browsing() => self.notify("no earlier messages yet", Duration::from_secs(3)),
            None => {}
        }
    }

    /// The down arrow: a row down, and from the last row to the message
    /// sent after the one on show, ending with what was being typed.
    fn bar_down(&mut self) {
        if self.prompt.down(self.bar_width()) {
            return;
        }
        if std::mem::take(&mut self.history_left) {
            // One press too many on the way back out of the earlier
            // messages. Passed on to the agent it would make the next up
            // arrow the agent's as well.
            return;
        }
        if let Some(later) = self.history.newer() {
            self.prompt.set(&later);
            self.history_left = !self.history.browsing() && self.prompt.is_empty();
        }
    }

    /// The names that finish the word being typed after a slash or an at
    /// sign: alb's commands, the agents and the models.
    fn completions(&self) -> Vec<String> {
        let Some(word) = self.prompt.naming() else { return Vec::new() };
        if word.starts_with('/') {
            return COMMANDS.iter().map(|(command, _)| command.to_string()).filter(|c| c.starts_with(word)).collect();
        }
        let typed = word[1..].to_lowercase();
        let (agents, models) = self.names();
        let mut found: Vec<String> = agents
            .iter()
            .chain(&models)
            .filter(|name| name.starts_with(&typed))
            .map(|name| format!("@{name}"))
            .collect();
        found.dedup();
        found
    }

    /// Tab in the bar: finishes the name being typed, or as much of it as
    /// every match agrees on. False when there is no name to finish.
    fn complete_name(&mut self) -> bool {
        let matches = self.completions();
        let Some(first) = matches.first() else { return false };
        let finished = if matches.len() == 1 {
            format!("{first} ")
        } else {
            let mut common = first.clone();
            for other in &matches[1..] {
                let same = common.chars().zip(other.chars()).take_while(|(a, b)| a == b).count();
                common = common.chars().take(same).collect();
            }
            common
        };
        if finished.chars().count() > self.prompt.text().chars().count() {
            self.prompt.set(&finished);
        }
        true
    }

    fn on_paste(&mut self, text: &str) {
        self.selection = None;
        if self.panel.is_some() {
            return;
        }
        if let Some(slash) = &mut self.slash {
            slash.known = false;
        }
        if self.bar_has_cursor(Instant::now()) {
            self.history.stop();
            self.prompt.insert_str(text);
        } else if let Some(tab) = self.tabs.get_mut(self.active)
            && tab.running()
        {
            tab.used = true;
            tab.talk.said(Instant::now());
            tab.emu.scroll_to_bottom();
            tab.write(encode_paste(text, tab.emu.screen().bracketed_paste()));
        }
    }

    // ---- prompt bar ------------------------------------------------------

    fn notify(&mut self, text: impl Into<String>, shown_for: Duration) {
        self.notice = Some(Notice { text: text.into(), until: Instant::now() + shown_for });
    }

    fn submit(&mut self) {
        let names: Vec<String> = self.tabs.iter().map(|t| t.spec.name.clone()).collect();
        let models = self.router.model_aliases(&names);
        let line = self.prompt.text().to_string();
        let submission = parse_submission(&line, &names, &models);
        // What the up arrow brings back: messages, and a loop, which is
        // long to type. alb's other commands are one short word each, and
        // the last of them before a restart is always /quit.
        if matches!(submission, Submission::Task { .. } | Submission::Loop { .. }) {
            self.history.push(&line);
        }
        match submission {
            Submission::Empty => self.focus = self.home(),
            Submission::Task { target, text } => self.dispatch(target, text),
            Submission::Pin(name) => {
                if names.contains(&name) {
                    self.notify(format!("pinned to {name} · /unpin lets alb choose again"), Duration::from_secs(5));
                    self.pin = Some(name);
                    self.prompt.clear();
                    self.focus = self.home();
                } else {
                    self.notify(
                        format!("no agent called {name} · there is {}", names.join(", ")),
                        Duration::from_secs(5),
                    );
                }
            }
            Submission::PinHere => match names.get(self.active).cloned() {
                Some(name) => {
                    self.notify(format!("pinned to {name} · /unpin lets alb choose again"), Duration::from_secs(5));
                    self.pin = Some(name);
                    self.prompt.clear();
                    self.focus = self.home();
                }
                None => self.notify("there is no agent to pin", Duration::from_secs(4)),
            },
            Submission::NextTab => {
                self.prompt.clear();
                self.cycle_tab(1);
                self.focus = self.home();
            }
            Submission::Loop { every_secs, task } => self.add_loop(every_secs, task),
            Submission::LoopStop(id) => match self.jobs.iter().position(|job| job.id == id) {
                Some(at) => {
                    let job = self.jobs.remove(at);
                    stop_process(&job.pid);
                    self.prompt.clear();
                    self.focus = self.home();
                    let runs = if job.runs == 1 { "1 run".to_string() } else { format!("{} runs", job.runs) };
                    self.notify(format!("{id} stopped after {runs}"), Duration::from_secs(5));
                }
                None => self.notify(format!("no loop called {id} · /loops lists them"), Duration::from_secs(5)),
            },
            Submission::Loops => {
                self.open_panel(Panel::Loops);
                self.prompt.clear();
                self.focus = self.home();
            }
            Submission::Usage => {
                self.open_panel(Panel::Usage);
                self.prompt.clear();
                self.focus = self.home();
            }
            Submission::Unpin => {
                self.pin = None;
                self.prompt.clear();
                self.focus = self.home();
                self.notify("unpinned · alb chooses the agent again", Duration::from_secs(4));
            }
            Submission::SwitchTab(which) => {
                let index = names
                    .iter()
                    .position(|n| *n == which)
                    .or_else(|| which.parse::<usize>().ok().and_then(|n| n.checked_sub(1)))
                    .filter(|i| *i < self.tabs.len());
                match index {
                    Some(index) => {
                        self.show_tab(index);
                        self.prompt.clear();
                        self.focus = self.home();
                    }
                    None => self.notify(
                        format!("no agent called {which} · there is {}", names.join(", ")),
                        Duration::from_secs(5),
                    ),
                }
            }
            Submission::Quit => self.should_quit = true,
            Submission::Restart => {
                self.prompt.clear();
                self.focus = self.home();
                if self.active < self.tabs.len() {
                    self.start(self.active);
                }
            }
            Submission::Help => {
                self.prompt.clear();
                self.focus = self.home();
                self.notice = None;
                self.open_panel(Panel::Help);
            }
            Submission::Mouse(wanted) => {
                self.mouse = wanted.unwrap_or(!self.mouse);
                self.prompt.clear();
                self.focus = self.home();
                let state = if self.mouse {
                    "mouse on: wheel scrolls, drag copies"
                } else {
                    "mouse off: your terminal handles selection, scroll with shift+pgup"
                };
                self.notify(state, Duration::from_secs(5));
            }
            Submission::NotYet(message) => self.notify(message, Duration::from_secs(5)),
        }
    }

    // ---- routing ---------------------------------------------------------

    /// Why an agent cannot take a task right now, or `None` when it can.
    fn unavailable(&self, candidate: &Candidate) -> Option<String> {
        let now = epoch_now();
        match self.tabs.iter().find(|tab| tab.spec.name == candidate.agent) {
            None => Some("is not configured".into()),
            Some(tab) if matches!(tab.state, TabState::Failed(_)) => Some("could not start".to_string()),
            Some(tab) => {
                let family = family_key(tab.spec.kind(), &candidate.agent, candidate.model.as_deref());
                // A refusal filed under the agent itself came from a model
                // alb could not name. It was not a family whose own figures
                // show quota left.
                let spared = self.quotas.health(&candidate.agent, now) == Health::Cooling
                    && family.as_deref().is_some_and(|family| self.quotas.has_room(family, now));
                let whole = if spared { None } else { self.quotas.unavailable(&candidate.agent, now) };
                whole.or_else(|| {
                    let family = family?;
                    let reason = self.quotas.unavailable(&family, now)?;
                    // Only this family of the agent's models is out: say
                    // which, or it reads as if the whole agent were.
                    let models = family.split_once(':').map_or("", |(_, models)| models);
                    Some(reason.replace("is out of quota", &format!("is out of {models} quota")))
                })
            }
        }
    }

    /// How a choice's quota stands against the clock.
    fn pace(&self, candidate: &Candidate) -> Pace {
        let now = epoch_now();
        let whole = self.quotas.pace(&candidate.agent, now);
        let kind = self.tabs.iter().find(|tab| tab.spec.name == candidate.agent).map(|tab| tab.spec.kind());
        match kind.and_then(|kind| family_key(kind, &candidate.agent, candidate.model.as_deref())) {
            // Counted per family of models: the family's figures are the
            // ones that say anything, unless the whole agent is worse off.
            Some(family) => {
                let part = self.quotas.pace(&family, now);
                if whole.words.is_none() || part.spare < whole.spare { part } else { whole }
            }
            None => whole,
        }
    }

    /// How the agent in a tab stands, on the model it is running.
    fn tab_health(&self, tab: &Tab, now: u64) -> Health {
        match self.quotas.health(&tab.spec.name, now) {
            Health::Ok => family_key(tab.spec.kind(), &tab.spec.name, tab.model.as_deref())
                .map_or(Health::Ok, |family| self.quotas.health(&family, now)),
            trouble => trouble,
        }
    }

    // ---- background loops ------------------------------------------------

    pub fn loop_runs(&self, id: &str) -> u32 {
        self.jobs.iter().find(|job| job.id == id).map_or(0, |job| job.runs)
    }

    pub fn loop_running(&self, id: &str) -> bool {
        self.jobs.iter().any(|job| job.id == id && job.running)
    }

    /// A choice for a loop: like any other, but the agent must have a mode
    /// that runs without a terminal.
    fn loop_unavailable(&self, candidate: &Candidate) -> Option<String> {
        let tab = self.tabs.iter().find(|tab| tab.spec.name == candidate.agent)?;
        if tab.spec.kind() == AgentKind::Other {
            return Some("cannot run in the background".to_string());
        }
        // Whether the tab is open does not matter here: a loop starts its
        // own process. Only the subscription has to be usable.
        let now = epoch_now();
        self.quotas.unavailable(&candidate.agent, now).or_else(|| {
            let family = family_key(tab.spec.kind(), &candidate.agent, candidate.model.as_deref())?;
            self.quotas.unavailable(&family, now)
        })
    }

    fn add_loop(&mut self, every_secs: u64, task: String) {
        let every = Duration::from_secs(every_secs);
        if every < self.timing.loop_min {
            let least = crate::quota::span(self.timing.loop_min.as_secs());
            self.notify(format!("loops must run at least {least} apart"), Duration::from_secs(6));
            return;
        }
        if !self.tabs.iter().any(|tab| tab.spec.kind() != AgentKind::Other) {
            self.notify(
                "no agent here can run in the background (claude, codex, agy and gemini can)",
                Duration::from_secs(8),
            );
            return;
        }
        self.jobs_started += 1;
        let id = format!("L{}", self.jobs_started);
        self.notify(
            format!(
                "{id} started · every {} · /loops shows it · /loop stop {id} ends it",
                crate::quota::span(every_secs)
            ),
            Duration::from_secs(8),
        );
        self.jobs.push(Job {
            id,
            every,
            task,
            runs: 0,
            next: Instant::now(),
            running: false,
            agent: String::new(),
            last: None,
            waiting: None,
            pid: Arc::new(AtomicU32::new(0)),
        });
        self.prompt.clear();
        self.focus = self.home();
    }

    /// Starts every loop whose time has come. One run at a time per loop.
    fn run_due_loops(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for at in 0..self.jobs.len() {
            if self.jobs[at].running || self.jobs[at].next > now {
                continue;
            }
            changed = true;
            let choice = self.router.choose(
                TaskType::Loop,
                Ask::default(),
                |candidate| self.loop_unavailable(candidate),
                |candidate| self.pace(candidate),
            );
            let command = choice.as_ref().and_then(|decision| {
                let spec = &self.tabs.iter().find(|tab| tab.spec.name == decision.candidate.agent)?.spec;
                let args = headless_command(spec, decision.candidate.model.as_deref(), &self.jobs[at].task)?;
                Some((spec.clone(), args, decision.candidate.clone()))
            });
            let Some((spec, args, candidate)) = command else {
                let job = &mut self.jobs[at];
                job.waiting = Some("waiting: every agent that could run it is out".to_string());
                job.next = now + job.every;
                continue;
            };

            let folder = self.plans_dir.parent().unwrap_or(&self.plans_dir).join("jobs").join(&self.jobs[at].id);
            let job = &mut self.jobs[at];
            job.runs += 1;
            job.running = true;
            job.waiting = None;
            job.agent = candidate.label();
            let log = folder.join(format!("run-{}.log", job.runs));
            let (id, pid, tx, cwd) = (job.id.clone(), job.pid.clone(), self.tx.clone(), self.cwd.clone());
            let agent = candidate.agent.clone();
            match self.sent.iter_mut().find(|(name, _)| *name == agent) {
                Some((_, count)) => *count += 1,
                None => self.sent.push((agent.clone(), 1)),
            }

            std::thread::spawn(move || {
                let _ = std::fs::create_dir_all(&folder);
                let started = std::process::Command::new(&spec.command)
                    .args(&args)
                    .current_dir(&cwd)
                    .envs(&spec.env)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn();
                let (code, text) = match started {
                    Ok(child) => {
                        pid.store(child.id(), Ordering::SeqCst);
                        let finished = child.wait_with_output();
                        pid.store(0, Ordering::SeqCst);
                        match finished {
                            Ok(output) => {
                                // Warnings first, so the last line of the
                                // log is the last thing the run itself said.
                                let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
                                text.push_str(&String::from_utf8_lossy(&output.stdout));
                                (output.status.code().unwrap_or(-1), text)
                            }
                            Err(error) => (-1, error.to_string()),
                        }
                    }
                    Err(error) => (-1, format!("cannot start {}: {error}", spec.command)),
                };
                let _ = std::fs::write(&log, &text);
                let tail: String =
                    text.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("").chars().take(160).collect();
                let limit = code != 0 && LIMIT_WORDS.iter().any(|words| text.contains(words));
                let _ = tx.send(AppEvent::Job { id, agent, code, tail, limit });
            });
        }
        changed
    }

    fn on_job(&mut self, id: &str, agent: &str, code: i32, tail: String, limit: bool) {
        // A loop stopped while its run was in flight has nothing to update.
        let Some(job) = self.jobs.iter_mut().find(|job| job.id == id) else { return };
        job.running = false;
        job.next = Instant::now() + job.every;
        job.last = Some((code, tail.clone()));
        if limit {
            self.on_signal(Signal::LimitHit { agent: agent.to_string(), resets_at: None, what: tail });
        } else if code != 0 {
            self.notify(
                format!("{id} failed in {agent} (exit {code}) · /loops shows the end of its output"),
                Duration::from_secs(10),
            );
        }
    }

    fn loops_report(&self) -> Vec<String> {
        let mut lines = vec!["Background loops".to_string(), String::new()];
        if self.jobs.is_empty() {
            lines.push("No loops. Start one with /loop every 10m: <task>".to_string());
        }
        let now = Instant::now();
        for job in &self.jobs {
            let state = match (&job.waiting, job.running, &job.last) {
                (Some(why), ..) => why.clone(),
                (None, true, _) => "running".to_string(),
                (None, false, None) => "not run yet".to_string(),
                (None, false, Some((0, _))) => "ok".to_string(),
                (None, false, Some((code, _))) => format!("failed (exit {code})"),
            };
            let next = if job.running {
                String::new()
            } else {
                format!("  next in {}", crate::quota::span(job.next.saturating_duration_since(now).as_secs()))
            };
            let every = crate::quota::span(job.every.as_secs());
            lines.push(format!("{}  every {every}  {}  run {}  {state}{next}", job.id, job.agent, job.runs));
            lines.push(format!("    {}", job.task));
            if let Some((_, tail)) = job.last.as_ref().filter(|(_, tail)| !tail.is_empty()) {
                lines.push(format!("    last output: {tail}"));
            }
        }
        lines.push(String::new());
        lines.push("Any key closes this.".to_string());
        lines
    }

    // ---- quota and handoff -----------------------------------------------

    fn on_signal(&mut self, signal: Signal) {
        let now = epoch_now();
        // A limit or usage figure belongs to the family of models the agent
        // was running when it was reported. A lost login affects them all.
        // On a model alb did not choose, the agent's own status line says
        // which family it is: without that, one refusal would take all of
        // the agent's models out. Only a family the agent itself reported
        // figures for counts, since other lines can have the same shape.
        let family = match &signal {
            Signal::LoginNeeded { .. } => None,
            _ => self.tabs.iter().find(|tab| tab.spec.name == signal.agent()).and_then(|tab| {
                let (kind, name) = (tab.spec.kind(), &tab.spec.name);
                family_key(kind, name, tab.model.as_deref()).or_else(|| {
                    let shown = model_family(kind, tab.emu.screen())?;
                    self.quotas.families(name).contains(&shown).then(|| format!("{name}:{shown}"))
                })
            }),
        };
        let filed = family.map_or_else(|| signal.clone(), |family| signal.readdressed(family));
        if self.quotas.apply(&filed, now)
            && let Some(file) = &self.state_file
        {
            // Losing this only means relearning it at the next refusal.
            let _ = self.quotas.save(file);
        }
        match &signal {
            Signal::LimitHit { agent, .. } => self.stranded(agent, "hit its limit"),
            Signal::LoginNeeded { agent } => {
                self.notify(
                    format!("{agent} needs you to sign in again · alb routes around it"),
                    Duration::from_secs(8),
                );
                self.stranded(agent, "needs a new sign-in");
            }
            Signal::Usage { .. } | Signal::Working { .. } => {}
        }
        self.cooling = self.cooling_now(now);
    }

    fn cooling_now(&self, now: u64) -> Vec<String> {
        self.tabs
            .iter()
            .filter(|tab| self.tab_health(tab, now) == Health::Cooling)
            .map(|tab| tab.spec.name.clone())
            .collect()
    }

    /// The usage dashboard: every subscription's windows, then how the
    /// work has been spread.
    fn usage_report(&self, now: u64) -> Vec<String> {
        const LABEL: usize = 14;
        let mut lines = vec!["Usage".to_string(), String::new()];
        fn rows_under(lines: &mut Vec<String>, label: String, rows: Vec<String>) {
            for (i, row) in rows.iter().enumerate() {
                let label = if i == 0 { label.as_str() } else { "" };
                lines.push(format!("{label:<LABEL$}{row}"));
            }
        }
        let mut section = |label: String, rows: Vec<String>| rows_under(&mut lines, label, rows);
        for tab in &self.tabs {
            let name = &tab.spec.name;
            let own = self.quotas.report(name, now);
            let mut families: Vec<(String, Vec<String>)> = Vec::new();
            for family in self.quotas.families(name) {
                let rows = self.quotas.report(&format!("{name}:{family}"), now);
                // Families that share one allowance report the same lines.
                if !rows.is_empty() && !families.iter().any(|(_, seen)| *seen == rows) {
                    families.push((family, rows));
                }
            }
            if own.is_empty() && families.is_empty() {
                section(name.clone(), vec!["nothing known yet".to_string()]);
            }
            if !own.is_empty() {
                section(name.clone(), own);
            }
            for (family, rows) in families {
                section(format!("{name} {family}"), rows);
            }
        }
        // What the figures above mean for the next message: the choice the
        // router would make this moment for each kind of work.
        let choices: Vec<String> = [TaskType::Build, TaskType::Plan, TaskType::Routine]
            .into_iter()
            .map(|task| {
                let ask = Ask { pin: self.pin.as_deref(), ..Ask::default() };
                match self.router.choose(task, ask, |c| self.unavailable(c), |c| self.pace(c)) {
                    Some(decision) => format!("{} → {} ({})", task.label(), decision.candidate.label(), decision.why),
                    None => format!("{} → no agent can take it right now", task.label()),
                }
            })
            .collect();
        lines.push(String::new());
        rows_under(&mut lines, "A new task".to_string(), choices);
        lines.push("A message in a conversation stays with its agent while that agent can run.".to_string());
        lines.push(String::new());
        lines.push(if self.sent.is_empty() {
            "No tasks sent since alb started.".to_string()
        } else {
            let spread: Vec<String> = self.sent.iter().map(|(agent, count)| format!("{count} to {agent}")).collect();
            format!("Tasks sent since alb started: {}", spread.join(", "))
        });
        lines.push(String::new());
        lines.push("Any key closes this.".to_string());
        lines
    }

    /// Says so when an agent's limit has lifted.
    fn check_quota(&mut self, now: Instant) -> bool {
        // While a handoff counts down the seconds shown must keep moving.
        let mut changed = self.handoff.is_some();
        if self.handoff.as_ref().is_some_and(|handoff| handoff.due <= now) {
            self.hand_over();
        }
        let cooling = self.cooling_now(epoch_now());
        if cooling != self.cooling {
            if let Some(back) = self.cooling.iter().find(|name| !cooling.contains(name)) {
                self.notify(format!("↺ {back} is available again"), Duration::from_secs(8));
            }
            self.cooling = cooling;
            changed = true;
        }
        changed
    }

    /// An agent can no longer run what it was given. If it was in use,
    /// arrange for the task to move after a short, cancellable wait.
    fn stranded(&mut self, agent: &str, reason: &'static str) {
        let Some(index) = self.tabs.iter().position(|tab| tab.spec.name == agent) else { return };
        // Nothing was asked of it, so there is nothing to move.
        if !self.tabs[index].used || self.handoff.is_some() {
            return;
        }
        let long = Duration::from_secs(20);
        if self.tabs[index].own_command {
            self.notify(
                format!("⚠ {agent} {reason} · that was a command of its own, so nothing was handed over"),
                long,
            );
            return;
        }
        if self.pin.as_deref() == Some(agent) {
            self.notify(
                format!("⚠ {agent} {reason} · pinned to {agent}, so nothing was moved · /unpin lets alb move it"),
                long,
            );
            return;
        }
        match self.successor(index) {
            Some(decision) => {
                self.notice = None;
                self.handoff = Some(Handoff {
                    from: index,
                    due: Instant::now() + self.timing.handoff_delay,
                    to: decision.candidate.label(),
                    reason,
                });
            }
            None => self.notify(format!("⚠ {agent} {reason} · no other agent can take over"), long),
        }
    }

    /// Who would take over the last task of the agent in tab `from`.
    fn successor(&self, from: usize) -> Option<Decision> {
        let tab = self.tabs.get(from)?;
        let task = tab.last_task.as_deref().map_or(TaskType::Build, |text| self.router.classify(text));
        let ask = Ask { pin: self.pin.as_deref(), ..Ask::default() };
        self.router
            .choose(task, ask, |choice| self.unavailable(choice), |choice| self.pace(choice))
            .filter(|decision| decision.candidate.agent != tab.spec.name)
    }

    fn handoff_notice(&self) -> Option<String> {
        let handoff = self.handoff.as_ref()?;
        let from = &self.tabs.get(handoff.from)?.spec.name;
        let left = handoff.due.saturating_duration_since(Instant::now()).as_secs_f32().ceil();
        Some(format!("⚠ {from} {} · handing over to {} in {left:.0}s · Esc cancels", handoff.reason, handoff.to))
    }

    /// Moves the stranded task: snapshot the project, pick the next agent
    /// afresh, and tell it where things stand.
    fn hand_over(&mut self) {
        let Some(handoff) = self.handoff.take() else { return };
        let Some(old) = self.tabs.get(handoff.from) else { return };
        let from = old.spec.name.clone();
        let request = old.last_task.clone();
        let Some(mut decision) = self.successor(handoff.from) else {
            self.notify(format!("⚠ {from} {} · no other agent can take over", handoff.reason), Duration::from_secs(20));
            return;
        };
        if self.plan.as_ref().is_some_and(|plan| plan.tab == handoff.from) {
            self.plan = None;
        }

        let mut why = format!("{from} {}", handoff.reason);
        if let Some(repo) = &self.repo_root {
            let scratch = self.plans_dir.parent().unwrap_or(&self.plans_dir);
            let _ = std::fs::create_dir_all(scratch);
            let name = format!("{}-{from}", epoch_now());
            if let Ok(id) =
                snapshot(repo, scratch, &name, &format!("alb: before handing {from}'s task to another agent"))
            {
                why.push_str(&format!(" · snapshot {id}"));
            }
        }
        decision.why = why;

        // What was asked leads, as in any other message, and alb's note
        // follows: the record of the conversation then shows the request
        // and not the note.
        let reason = if handoff.reason == "hit its limit" { "hit its usage limit" } else { "lost its sign-in" };
        let lead = request.clone().unwrap_or_else(|| "Carry on with the last request.".to_string());
        let so_far = self.catch_up(&decision.candidate.agent).unwrap_or_else(|| match self.state_file() {
            Some(file) => format!("First read {} for where the work stands.", file.display()),
            None => "Nothing is known here of what was said before.".to_string(),
        });
        let typed = format!(
            "{lead}\n\n{MOVED_NOTE} ({from}), which {reason} part-way through. You are taking over. {so_far} \
             It may have stopped in the middle of a change: check git status and git diff for what it had already done.)"
        );
        self.send_task(&decision, "handoff", typed, request.unwrap_or_default());
    }

    /// A task from the prompt bar: decide who gets it, then hand it over.
    fn dispatch(&mut self, target: Option<Target>, text: String) {
        // A CLI's own command (/compact, /model ...) is for the agent on
        // screen. It is not a task and is not routed. Nor is a line for its
        // shell (!ls), whoever it is sent to: it goes as it is, because a
        // shell would run a note from alb as commands.
        if is_shell_line(&text) || (target.is_none() && is_cli_command(&text)) {
            let index = self.own_tab(target.as_ref());
            // An agent that is named is shown, and with that started when
            // it has not run yet.
            if let Some(index) = index.filter(|index| *index != self.active) {
                self.show_tab(index);
            }
            let Some(index) = index.filter(|index| self.tabs[*index].running()) else {
                self.notify("that agent is not running · Enter in its tab starts it", Duration::from_secs(5));
                return;
            };
            self.tabs[index].own_command = true;
            self.enqueue(index, vec![Step::WaitReady, Step::Paste(text.clone()), Step::Enter], text);
            self.prompt.clear();
            self.focus = self.home();
            return;
        }

        // A plan is waiting for a yes. What is typed now is about that
        // plan. A clear approval builds it; otherwise its author revises it
        // and stops again.
        if self.cfg.auto
            && target.is_none()
            && self.plan.as_ref().is_some_and(|plan| plan.finished.is_some())
            && clearly_approves_plan(&text)
        {
            self.prompt.clear();
            return self.approve_plan();
        }
        if self.cfg.auto
            && target.is_none()
            && let Some(plan) = self.plan.as_mut().filter(|plan| plan.finished.is_some())
        {
            plan.finished = None;
            plan.sent_at = None;
            let index = plan.tab;
            let typed = format!(
                "{text}\n\n{PLAN_NOTE} If this changes the plan, update {}, then stop again: the plan still needs approval.",
                plan.path.display()
            );
            self.show_tab(index);
            let name = self.tabs[index].spec.name.clone();
            self.tabs[index].why = Some(format!("plan → {name} (your changes to the plan)"));
            self.enqueue(index, vec![Step::WaitReady, Step::Paste(typed), Step::Enter], text);
            self.notice = None;
            self.prompt.clear();
            self.focus = self.home();
            return;
        }

        let Some(Routed { task, decision, from }) = self.route(target.as_ref(), &text) else {
            self.notify("no agent can take this task right now", Duration::from_secs(6));
            return;
        };
        // The conversation moves to another agent: it is told what was said.
        let context = from.map_or(String::new(), |from| self.moved_note(&from, &decision.candidate.agent));
        if task == TaskType::Plan {
            self.begin_plan(&decision, text, &context);
        } else {
            self.send_task(&decision, task.label(), format!("{text}{context}"), text);
        }
    }

    /// The tab that gets a CLI's own command or a line for its shell: the
    /// one on screen, or the agent named in front of it.
    fn own_tab(&self, target: Option<&Target>) -> Option<usize> {
        let named = |name: &str| self.tabs.iter().position(|tab| tab.spec.name == name);
        match target {
            None => Some(self.active).filter(|index| *index < self.tabs.len()),
            Some(Target::Agent(name)) => named(name),
            Some(Target::Model(alias)) => self.router.resolve_model(alias).and_then(|choice| named(&choice.agent)),
        }
    }

    /// Who gets a message, and why. Nothing is sent or changed here: the
    /// status line asks the same question while the message is typed.
    fn route(&self, target: Option<&Target>, text: &str) -> Option<Routed> {
        let task = self.router.classify(text);
        let (agent, model) = match target {
            Some(Target::Agent(name)) => (Some(name.as_str()), None),
            Some(Target::Model(name)) => (None, Some(name.as_str())),
            None => (None, None),
        };
        // With every message going through alb, most are follow-ups: they
        // belong with the agent that already holds the conversation, for as
        // long as it can run. Once that conversation has gone quiet the
        // message may be a new task: the agent keeps it unless another
        // subscription is clearly better off.
        let holder = if self.cfg.auto { self.holder() } else { None };
        let live = self.conversation_is_live();
        let on_model = self.tabs.get(self.active).and_then(|tab| tab.model.as_deref());
        let stay = holder.as_deref().filter(|_| live).map(|agent| Stay { agent, model: on_model });
        let last = holder.as_deref().filter(|_| !live);
        let ask = Ask { pin: self.pin.as_deref(), agent, model, stay, last, ..Ask::default() };
        let decision = self.router.choose(task, ask, |choice| self.unavailable(choice), |choice| self.pace(choice))?;
        let from = holder.filter(|from| *from != decision.candidate.agent);
        Some(Routed { task, decision, from })
    }

    /// What Enter would do with the message in the bar, for the status
    /// line: who gets it, on which model, and why. `None` when the bar
    /// holds no message for an agent.
    fn preview(&self) -> Option<String> {
        let names: Vec<String> = self.tabs.iter().map(|tab| tab.spec.name.clone()).collect();
        let models = self.router.model_aliases(&names);
        let Submission::Task { target, text } = parse_submission(self.prompt.text(), &names, &models) else {
            return None;
        };
        // A line for a CLI's shell is not routed and nothing is added to it.
        if is_shell_line(&text) {
            let name = &self.tabs.get(self.own_tab(target.as_ref())?)?.spec.name;
            return Some(format!("↵ {name} runs this in its shell mode · sent as typed"));
        }
        // A command of the CLI goes to the agent on screen as it is, and
        // what is typed while a plan waits is about that plan.
        if target.is_none() && (is_cli_command(&text) || (self.cfg.auto && self.plan_waits())) {
            return None;
        }
        let Some(routed) = self.route(target.as_ref(), &text) else {
            return Some("↵ no agent can take this right now · /usage shows why".to_string());
        };
        let candidate = &routed.decision.candidate;
        let index = self.tabs.iter().position(|tab| tab.spec.name == candidate.agent)?;
        let fit = self.fit(index, candidate);
        let kept = fit.kept.map_or(String::new(), |reason| format!(" · model not changed: {reason}"));
        let mut line = format!("↵ {} → {} ({}{kept})", routed.task.label(), fit.shown, routed.decision.why);
        // The message is about to leave the agent on screen and nobody
        // asked for that: say how to overrule it, if that would work.
        if let Some(from) = routed.from.filter(|_| target.is_none() && self.pin.is_none()) {
            let ask = Ask { agent: Some(&from), ..Ask::default() };
            let there = self.router.choose(routed.task, ask, |c| self.unavailable(c), |c| self.pace(c));
            if there.is_some_and(|decision| self.unavailable(&decision.candidate).is_none()) {
                line.push_str(&format!(" · @{from} keeps it here"));
            }
        }
        Some(line)
    }

    /// How the tab at `index` will run `candidate`: on the model the router
    /// chose, when the tab can be put on it without losing anything.
    fn fit(&self, index: usize, candidate: &Candidate) -> Fit {
        let tab = &self.tabs[index];
        let as_chosen = Fit { shown: candidate.label(), kept: None, change: None };
        let Some(model) = candidate.model.as_ref().filter(|model| tab.running() && tab.model.as_ref() != Some(*model))
        else {
            return as_chosen;
        };
        let name = &tab.spec.name;
        let kind = tab.spec.kind();
        let fixed_in_config = tab.spec.args.iter().any(|arg| arg == "--model" || arg == "-m");
        // A model is changed by restarting the program. With nothing said
        // yet that costs nothing. Otherwise the conversation must survive:
        // only Claude Code can pick a session back up by id, only when alb
        // knows the id, and never while work is in flight that a restart
        // would throw away.
        let blocker = if fixed_in_config {
            Some("the config fixes its model".to_string())
        } else if kind == AgentKind::Other {
            Some(format!("{name} takes no model"))
        } else if !tab.used {
            None
        } else if kind != AgentKind::Claude {
            Some(format!("{name} cannot change model in a running session"))
        } else if tab.last_output.is_some_and(|at| at.elapsed() < self.timing.plan_quiet) {
            Some(format!("{name} is busy"))
        } else if tab.session_id.is_none() {
            Some("alb cannot name this session".to_string())
        } else {
            None
        };
        if let Some(reason) = blocker {
            let shown = match &tab.model {
                Some(current) => format!("{name}·{current}"),
                None => name.clone(),
            };
            return Fit { shown, kept: Some(reason), change: None };
        }
        // Claude Code refuses to resume a session in which nothing was
        // said, so ask whether anything was.
        let empty = tab.session_id.as_deref().is_some_and(|id| {
            self.watch.as_ref().and_then(|watch| watch.has_conversation(&tab.spec, id)) == Some(false)
        });
        Fit { change: Some((model.clone(), tab.used && !empty)), ..as_chosen }
    }

    /// The agent on screen, when a conversation is going on with it.
    fn holder(&self) -> Option<String> {
        self.tabs.get(self.active).filter(|tab| tab.used && tab.running()).map(|tab| tab.spec.name.clone())
    }

    /// True while the talk with the agent on screen is still going: the
    /// last word, or the agent's last work on it, is not long ago.
    fn conversation_is_live(&self) -> bool {
        self.tabs
            .get(self.active)
            .is_some_and(|tab| !tab.steps.is_empty() || tab.talk.live(Instant::now(), self.timing.conversation_idle))
    }

    /// The file that says where the work stands, when the memory layer
    /// keeps one.
    fn state_file(&self) -> Option<PathBuf> {
        self.plans_dir.parent().map(|folder| folder.join("state.md")).filter(|file| file.exists())
    }

    /// The part of the conversation the agent called `to` has not seen,
    /// ready to be put into a message for it. `None` when the agents' logs
    /// are not followed or hold nothing new for it.
    fn catch_up(&self, to: &str) -> Option<String> {
        let brief = self.watch.as_ref()?.brief(to)?;
        Some(format!("You have not seen this part of it, oldest first:\n\n{brief}"))
    }

    /// What a message carries when it leaves the agent that has the
    /// conversation: the next agent starts without it. What was said goes
    /// along in the message itself. Sending the agent off to read a file
    /// and the git diff first cost it half a minute and a good deal of
    /// quota, and it found nothing when the file had not caught up.
    fn moved_note(&self, from: &str, to: &str) -> String {
        let so_far = self.catch_up(to).unwrap_or_else(|| {
            let look = match self.state_file() {
                Some(file) => format!(
                    "first read {} for where the work stands, and check git status and git diff for changes already made",
                    file.display()
                ),
                None => "check git status and git diff for changes already made".to_string(),
            };
            format!("If the request depends on it, {look}.")
        });
        format!("\n\n{MOVED_NOTE} ({from}). {so_far})")
    }

    /// Shows the chosen agent, puts it on the chosen model and queues the
    /// text to be typed once its input box is up. `typed` is what the agent
    /// receives; `original` is what the user wrote, handed back to the
    /// prompt bar if the agent never gets ready. Returns the agent's tab.
    fn send_task(&mut self, decision: &Decision, label: &str, typed: String, original: String) -> Option<usize> {
        let candidate = &decision.candidate;
        let Some(index) = self.tabs.iter().position(|tab| tab.spec.name == candidate.agent) else {
            self.notify(format!("no agent called {}", candidate.agent), Duration::from_secs(4));
            return None;
        };

        let Fit { shown, kept, change } = self.fit(index, candidate);
        let mut note = kept.map_or(String::new(), |reason| format!(" · model not changed: {reason}"));
        if self.tabs[index].running() {
            self.show_tab(index);
            if let Some((model, keep_conversation)) = change {
                note = if keep_conversation && decision.why == "same conversation" {
                    format!(" · now on {model}")
                } else if keep_conversation {
                    format!(" · same conversation, now on {model}")
                } else {
                    format!(" · started on {model}")
                };
                self.tabs[index].model = Some(model);
                self.launch(index, keep_conversation);
            }
        } else {
            if candidate.model.is_some() {
                self.tabs[index].model = candidate.model.clone();
            }
            self.show_tab(index);
            if !self.tabs[index].running() {
                // It had exited or failed before: try again.
                self.start(index);
            }
        }
        let steps = vec![Step::WaitReady, Step::Paste(typed), Step::Enter];

        self.tabs[index].own_command = false;
        self.tabs[index].why = Some(format!("{label} → {shown} ({}{note})", decision.why));
        if !original.is_empty() {
            self.tabs[index].last_task = Some(original.clone());
        }
        let agent = &self.tabs[index].spec.name;
        match self.sent.iter_mut().find(|(name, _)| name == agent) {
            Some((_, count)) => *count += 1,
            None => self.sent.push((agent.clone(), 1)),
        }
        self.enqueue(index, steps, original);
        self.notice = None;
        self.prompt.clear();
        self.focus = self.home();
        Some(index)
    }

    fn enqueue(&mut self, index: usize, steps: Vec<Step>, task_text: String) {
        let give_up_at = Instant::now() + self.timing.ready_timeout;
        let tab = &mut self.tabs[index];
        tab.steps.extend(steps);
        tab.give_up_at = Some(give_up_at);
        tab.task_text = Some(task_text);
        tab.ready_since = None;
    }

    fn is_driving(&self) -> bool {
        self.tabs.iter().any(|tab| !tab.steps.is_empty()) || self.plan.as_ref().is_some_and(|p| p.finished.is_none())
    }

    /// Carries out whatever queued steps can be done now.
    fn drive(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for index in 0..self.tabs.len() {
            if !self.tabs[index].steps.is_empty() && self.drive_tab(index, now) {
                self.give_up(index);
                changed = true;
            }
        }
        changed
    }

    /// Returns true when alb should stop waiting for this agent.
    fn drive_tab(&mut self, index: usize, now: Instant) -> bool {
        /// The input box must stay on screen this long before alb types.
        const STEADY: Duration = Duration::from_millis(400);
        /// For a program alb has no pattern for: this long without output.
        const QUIET: Duration = Duration::from_millis(300);
        /// How long a box that vanished right after the paste is waited
        /// for before the message is taken back.
        const BOX_BACK: Duration = Duration::from_secs(1);
        /// How often Enter is pressed for one message at most.
        const ENTER_TRIES: u8 = 4;

        let again = self.timing.enter_again;
        let tab = &mut self.tabs[index];
        if !tab.running() {
            return true;
        }
        loop {
            if tab.not_before.is_some_and(|at| at > now) {
                return false;
            }
            let Some(step) = tab.steps.front().cloned() else {
                tab.task_text = None;
                return false;
            };
            match step {
                Step::WaitReady => {
                    let kind = tab.spec.kind();
                    let ready = match kind {
                        AgentKind::Claude | AgentKind::Codex | AgentKind::Agy => {
                            if input_ready(kind, tab.emu.screen()) {
                                now.duration_since(*tab.ready_since.get_or_insert(now)) >= STEADY
                            } else {
                                tab.ready_since = None;
                                false
                            }
                        }
                        AgentKind::Gemini | AgentKind::Other => {
                            tab.last_output.is_some_and(|at| now.duration_since(at) >= QUIET)
                        }
                    };
                    if !ready {
                        return tab.give_up_at.is_some_and(|at| now >= at);
                    }
                }
                Step::Paste(text) => {
                    tab.used = true;
                    tab.talk.said(now);
                    tab.emu.scroll_to_bottom();
                    let bracketed = tab.emu.screen().bracketed_paste();
                    // The mark that opens a CLI's shell mode has to be
                    // typed. agy takes a pasted one for the start of a
                    // message and asks its model.
                    let bytes = match text.trim_start().strip_prefix('!').filter(|_| is_shell_line(&text)) {
                        Some(command) => [b"!".as_slice(), &encode_paste(command.trim_start(), bracketed)].concat(),
                        None => encode_paste(&text, bracketed),
                    };
                    tab.write(bytes);
                    tab.not_before = Some(now + SUBMIT_DELAY);
                    tab.pasted = Some((text, now));
                }
                Step::Enter => {
                    // Enter sends a message only where the message is. A
                    // question that opened over the box since the paste
                    // (codex asks about a new version this way) would take
                    // the key as its answer.
                    let kind = tab.spec.kind();
                    if readable(kind)
                        && let Some((text, since)) = &tab.pasted
                        && !shows_message(kind, tab.emu.screen(), text)
                        && !input_ready(kind, tab.emu.screen())
                    {
                        if now.duration_since(*since) < BOX_BACK {
                            return false;
                        }
                        tab.pasted = None;
                        tab.box_lost = true;
                        return true;
                    }
                    let sent = tab.pasted.take();
                    tab.write(b"\r".to_vec());
                    tab.not_before = Some(now + Duration::from_millis(300));
                    // Where alb can read the box it looks again: a message
                    // that is still in it was not taken.
                    if readable(kind)
                        && let Some((text, _)) = sent
                    {
                        tab.steps.pop_front();
                        tab.steps.push_front(Step::Taken(text, 1));
                        tab.not_before = Some(now + again);
                        continue;
                    }
                }
                Step::Taken(text, pressed) => {
                    // A CLI can drop an Enter that reaches it too early:
                    // codex did, just after it had started, and the line
                    // stayed in its box. Enter is pressed again only where
                    // the message still stands, as the first one was.
                    let kind = tab.spec.kind();
                    let screen = tab.emu.screen();
                    let in_box =
                        still_shows_message(kind, screen, &text) && (is_shell_line(&text) || input_ready(kind, screen));
                    if in_box {
                        if pressed >= ENTER_TRIES {
                            tab.unsent = true;
                            return true;
                        }
                        tab.write(b"\r".to_vec());
                        tab.steps.pop_front();
                        tab.steps.push_front(Step::Taken(text, pressed + 1));
                        tab.not_before = Some(now + again * u32::from(pressed + 1));
                        continue;
                    }
                }
            }
            tab.steps.pop_front();
        }
    }

    /// The agent never showed its input box: hand the task back to the user.
    fn give_up(&mut self, index: usize) {
        let tab = &mut self.tabs[index];
        tab.steps.clear();
        let name = tab.spec.name.clone();
        let stopped = !tab.running();
        let box_lost = std::mem::take(&mut tab.box_lost);
        let unsent = std::mem::take(&mut tab.unsent);
        if unsent {
            // The message is in the agent's box. Put back in the bar as
            // well, it would be sent twice.
            tab.task_text = None;
        }
        if let Some(text) = tab.task_text.take() {
            self.prompt.set(&text);
            self.focus = Focus::Prompt;
        }
        if self.plan.as_ref().is_some_and(|plan| plan.tab == index) {
            self.plan = None;
        }
        let message = if stopped {
            format!("{name} is not running · your task is back in the prompt bar")
        } else if unsent {
            format!("{name} has not taken your message · it is still in its box · press Enter there to send it")
        } else if box_lost {
            format!("{name} opened something over its input box · nothing was sent · your message is back in the bar")
        } else {
            format!("{name} is not at its input box · answer what it asks, then press Enter to send")
        };
        self.notify(message, Duration::from_secs(12));
    }

    // ---- plans -----------------------------------------------------------

    /// A path as short as it can be shown: relative inside the project.
    fn show_path(&self, path: &Path) -> String {
        path.strip_prefix(&self.cwd).unwrap_or(path).display().to_string()
    }

    /// A file name for a plan, from the first words of the request.
    fn new_plan_path(&self, request: &str) -> PathBuf {
        let words: Vec<String> = request
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .take(6)
            .map(str::to_lowercase)
            .collect();
        let mut stem = if words.is_empty() { "plan".to_string() } else { words.join("-") };
        stem = stem.chars().take(50).collect();
        let mut path = self.plans_dir.join(format!("{stem}.md"));
        let mut number = 2;
        while path.exists() {
            path = self.plans_dir.join(format!("{stem}-{number}.md"));
            number += 1;
        }
        path
    }

    /// Sends a planning task. The agent is told to write the plan to a file
    /// and stop; nothing is built until the user says so.
    fn begin_plan(&mut self, decision: &Decision, request: String, context: &str) {
        // The agent creates the file; alb only makes sure the folder exists.
        let _ = std::fs::create_dir_all(&self.plans_dir);
        let path = self.new_plan_path(&request);
        let typed = format!(
            "{request}\n\n{PLAN_NOTE} Write the plan to {}, then stop: the plan needs approval before anything is built.{context}",
            path.display()
        );
        if let Some(index) = self.send_task(decision, TaskType::Plan.label(), typed, request) {
            let generation = self.tabs[index].generation;
            self.plan = Some(PlanRun { tab: index, generation, path, sent_at: None, finished: None });
        }
    }

    /// Notices when the planning agent has stopped, and asks the user.
    fn check_plan(&mut self, now: Instant) -> bool {
        let Some(plan) = &mut self.plan else { return false };
        if plan.finished.is_some() {
            return false;
        }
        let Some(tab) = self.tabs.get(plan.tab).filter(|tab| tab.generation == plan.generation && tab.running()) else {
            self.plan = None;
            return true;
        };
        if !tab.steps.is_empty() {
            return false;
        }
        let quiet = self.timing.plan_quiet;
        let since_sent = now.duration_since(*plan.sent_at.get_or_insert(now));
        let silent = tab.last_output.is_none_or(|at| now.duration_since(at) >= quiet);
        // A working agent keeps redrawing; one that asks a permission
        // question has no input box. Neither counts as finished.
        if since_sent < quiet || !silent || !input_ready(tab.spec.kind(), tab.emu.screen()) {
            return false;
        }
        let saved = std::fs::metadata(&plan.path).is_ok_and(|file| file.len() > 0);
        if !saved && since_sent < quiet * 3 {
            return false;
        }
        plan.finished = Some(saved);
        self.notice = None;
        // Do not pull the keyboard away from someone typing to the agent:
        // their next Enter would be taken as "build it".
        if self.last_agent_key.is_none_or(|at| now.duration_since(at) > Duration::from_secs(3)) {
            self.focus = Focus::Prompt;
        }
        true
    }

    /// The question shown while a finished plan waits for an answer.
    fn plan_question(&self) -> Option<String> {
        let plan = self.plan.as_ref()?;
        let saved = plan.finished?;
        let agent = &self.tabs.get(plan.tab)?.spec.name;
        Some(if saved {
            // The folder is long and always the same; the file name is what matters.
            let file = plan.path.file_name().unwrap_or_default().to_string_lossy();
            if self.auto_tab() {
                format!("✓ plan saved to plans/{file} · Enter builds it · Esc stops · or type what to change")
            } else {
                format!("✓ plan saved to plans/{file} · Enter builds it · n stops · e to edit")
            }
        } else {
            let no = if self.auto_tab() { "Esc" } else { "n" };
            format!("✓ {agent} stopped without saving a plan file · Enter builds it anyway · {no} stops")
        })
    }

    /// The user said yes. Building is a new task, so the choice is made
    /// afresh, with a preference for the agent that already has the context.
    fn approve_plan(&mut self) {
        let Some(plan) = self.plan.take() else { return };
        let Some(holder) = self.tabs.get(plan.tab).map(|tab| tab.spec.name.clone()) else { return };
        let ask = Ask { pin: self.pin.as_deref(), prefer: Some(&holder), ..Ask::default() };
        let Some(decision) =
            self.router.choose(TaskType::Build, ask, |choice| self.unavailable(choice), |choice| self.pace(choice))
        else {
            self.notify("no agent can build this right now", Duration::from_secs(6));
            return;
        };
        let path = plan.path.display();
        let typed = if decision.candidate.agent == holder {
            format!("The plan in {path} is approved. Build it now.")
        } else {
            format!("Build the plan in {path}. It was written in another agent's session, so read it first.")
        };
        self.send_task(&decision, TaskType::Build.label(), typed.clone(), typed);
    }

    // ---- mouse -----------------------------------------------------------

    /// Shift+PgUp and shift+PgDn. `pages` is 1 for older, -1 for newer.
    fn page(&mut self, pages: isize) {
        let half_screen = isize::try_from((self.pane_size().0 / 2).max(1)).unwrap_or(1);
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        if tab.emu.screen().alternate_screen() {
            // A full-screen program (Claude Code, vim, less) scrolls its own
            // content; give it the page key itself.
            let code = if pages > 0 { KeyCode::PageUp } else { KeyCode::PageDown };
            if let Some(bytes) = encode_key(KeyEvent::new(code, KeyModifiers::NONE), KeyModes::default()) {
                tab.write(bytes);
            }
        } else {
            tab.emu.scroll_by(pages * half_screen);
        }
    }

    /// The mouse wheel, for a program that does not read the mouse itself.
    fn scroll(&mut self, lines: isize) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        if tab.emu.screen().alternate_screen() {
            // A full-screen program has no history to scroll. Terminals send
            // it arrow keys instead, so do the same.
            let modes = KeyModes { application_cursor: tab.emu.screen().application_cursor() };
            let code = if lines > 0 { KeyCode::Up } else { KeyCode::Down };
            if let Some(arrow) = encode_key(KeyEvent::new(code, KeyModifiers::NONE), modes) {
                tab.write(arrow.repeat(lines.unsigned_abs()));
            }
        } else {
            tab.emu.scroll_by(lines);
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) {
        let areas = ui::layout(Rect::new(0, 0, self.size.0, self.size.1));
        let at = Position::new(mouse.column, mouse.row);
        let pressed = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));

        if pressed {
            if let Some(index) = self.tab_hitboxes.iter().position(|hitbox| hitbox.contains(at)) {
                self.show_tab(index);
                return;
            }
            // The bar as drawn: a long message makes it several rows tall.
            if areas.prompt.contains(at) || self.prompt_area.contains(at) {
                self.cancel_slash();
                self.focus = Focus::Prompt;
                return;
            }
        }
        if self.panel.is_some() {
            // The wheel scrolls a page of alb's own. Nothing else on it
            // answers to the mouse.
            match mouse.kind {
                MouseEventKind::ScrollUp => self.scroll_panel(-WHEEL_LINES),
                MouseEventKind::ScrollDown => self.scroll_panel(WHEEL_LINES),
                _ => {}
            }
            return;
        }
        if areas.pane.is_empty() {
            return;
        }
        let inside = areas.pane.contains(at);
        if !inside && !self.selecting {
            return;
        }
        // A drag that leaves the pane keeps selecting along its edge.
        let col = mouse.column.clamp(areas.pane.x, areas.pane.right() - 1) - areas.pane.x;
        let row = mouse.row.clamp(areas.pane.y, areas.pane.bottom() - 1) - areas.pane.y;
        if pressed {
            match &mut self.slash {
                // A click in the agent's menu may change what is in its
                // input box.
                Some(slash) => slash.known = false,
                None => self.focus = self.home(),
            }
        }

        let Some(tab) = self.tabs.get(self.active) else { return };
        let screen = tab.emu.screen();
        let mode = screen.mouse_protocol_mode();
        if tab.running() && mode != vt100::MouseProtocolMode::None && screen.scrollback() == 0 {
            // The program draws its own mouse interface. Hand events over.
            let wanted = match mouse.kind {
                MouseEventKind::Down(_) => true,
                MouseEventKind::Up(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    mode != vt100::MouseProtocolMode::Press
                }
                MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => mode != vt100::MouseProtocolMode::Press,
                MouseEventKind::Drag(_) => {
                    matches!(mode, vt100::MouseProtocolMode::ButtonMotion | vt100::MouseProtocolMode::AnyMotion)
                }
                MouseEventKind::Moved => mode == vt100::MouseProtocolMode::AnyMotion,
            };
            let encoding = match screen.mouse_protocol_encoding() {
                vt100::MouseProtocolEncoding::Default => MouseEncoding::Default,
                vt100::MouseProtocolEncoding::Utf8 => MouseEncoding::Utf8,
                vt100::MouseProtocolEncoding::Sgr => MouseEncoding::Sgr,
            };
            if wanted && let Some(bytes) = encode_mouse(mouse.kind, mouse.modifiers, col, row, encoding) {
                tab.write(bytes);
            }
            return;
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll(WHEEL_LINES),
            MouseEventKind::ScrollDown => self.scroll(-WHEEL_LINES),
            MouseEventKind::Down(MouseButton::Left) => {
                self.selection = Some(Selection { anchor: (row, col), head: (row, col) });
                self.selecting = true;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                if let Some(selection) = &mut self.selection {
                    selection.head = (row, col);
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.selecting => {
                self.selecting = false;
                match self.selection {
                    Some(selection) if selection.anchor != selection.head => self.copy(selection),
                    _ => self.selection = None,
                }
            }
            _ => {}
        }
    }

    fn copy(&mut self, selection: Selection) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let ((start_row, start_col), (end_row, end_col)) = selection.ordered();
        let text = tab.emu.screen().contents_between(start_row, start_col, end_row, end_col + 1);
        if text.is_empty() {
            return;
        }
        // OSC 52 reaches the clipboard even over ssh; the caller also hands
        // the text to the system clipboard for terminals that ignore it.
        self.host_out.extend_from_slice(format!("\x1b]52;c;{}\x07", crate::host::base64(text.as_bytes())).as_bytes());
        self.notify(format!("copied {} characters", text.chars().count()), Duration::from_secs(2));
        self.copied = Some(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{Health, Window};
    use crate::router::Router;
    use std::collections::BTreeMap;
    use std::sync::mpsc::{Receiver, sync_channel};

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;

    fn bash(name: &str, script: &str) -> AgentSpec {
        AgentSpec {
            name: name.into(),
            command: "/bin/bash".into(),
            args: vec!["--norc".into(), "-c".into(), script.into()],
            env: BTreeMap::new(),
        }
    }

    struct Rig {
        app: App,
        rx: Receiver<AppEvent>,
        /// Where plans are written in this test.
        plans: PathBuf,
    }

    /// A program on disk whose file name is `name`, so alb takes it for that
    /// vendor's CLI. It runs `body` as a bash script.
    fn fake_cli(dir: &std::path::Path, name: &str, body: &str) -> AgentSpec {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        AgentSpec { name: name.into(), command: path.display().to_string(), args: vec![], env: BTreeMap::new() }
    }

    /// What Claude Code's input box looks like: a prompt mark between rules.
    const CLAUDE_BOX: &str =
        "echo \"args: $*\"; printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; cat";

    fn quick() -> Timing {
        Timing {
            ready_timeout: Duration::from_secs(5),
            plan_quiet: Duration::from_millis(300),
            handoff_delay: Duration::from_millis(300),
            loop_min: Duration::from_secs(60),
            ask_settle: Duration::from_millis(80),
            ask_stuck: Duration::from_millis(300),
            conversation_idle: Duration::from_secs(60),
            working_for: Duration::from_millis(200),
            arrows_stay: Duration::from_secs(30),
            enter_again: Duration::from_millis(150),
        }
    }

    impl Rig {
        /// An 80x24 terminal, so each agent gets 21 rows.
        fn new(agents: Vec<AgentSpec>) -> Rig {
            Rig::with(agents, None)
        }

        fn with(agents: Vec<AgentSpec>, watch: Option<Box<dyn SessionWatch>>) -> Rig {
            Rig::build(agents, watch, false)
        }

        /// As the default config has it: typing goes through alb.
        fn auto(agents: Vec<AgentSpec>, watch: Option<Box<dyn SessionWatch>>) -> Rig {
            Rig::build(agents, watch, true)
        }

        fn build(agents: Vec<AgentSpec>, watch: Option<Box<dyn SessionWatch>>, auto: bool) -> Rig {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let plans = std::env::temp_dir().join(format!("alb-plans-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&plans);

            let (tx, rx) = sync_channel(1024);
            let names: Vec<String> = agents.iter().map(|a| a.name.clone()).collect();
            let router = Router::default().for_agents(&names);
            let cfg =
                Config { agents, mouse: true, scrollback: 1000, memory: false, claude_usage: false, router, auto };
            let env = Env {
                colors: HostColors::default(),
                cwd: std::env::temp_dir(),
                plans_dir: plans.clone(),
                watch,
                repo_root: None,
                state_file: None,
                history_file: None,
            };
            let mut app = App::new(cfg, 80, 24, env, tx);
            app.set_timing(quick());
            Rig { app, rx, plans }
        }

        /// Two agents that say they are ready and then echo what they get.
        fn echoing() -> Rig {
            let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), bash("two", "echo two-ready; cat")]);
            rig.wait("first agent to be ready", |app| app.screen_text(0).contains("one-ready"));
            rig
        }

        /// Lets agent output and timers run until `done` holds.
        fn wait(&mut self, what: &str, done: impl Fn(&App) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(&self.app) {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}; screen of active tab:\n{}\nstatus: {}",
                    self.app.screen_text(self.app.active()),
                    self.app.view().status
                );
                if let Ok(event) = self.rx.recv_timeout(Duration::from_millis(20)) {
                    self.app.handle(event);
                }
                self.app.tick(Instant::now());
            }
        }

        fn key(&mut self, code: KeyCode, mods: KeyModifiers) {
            self.app.handle(AppEvent::Term(Event::Key(KeyEvent::new(code, mods))));
        }
        fn press(&mut self, code: KeyCode) {
            self.key(code, NONE);
        }
        fn type_text(&mut self, text: &str) {
            for c in text.chars() {
                self.press(KeyCode::Char(c));
            }
        }
        fn open_prompt(&mut self) {
            self.key(KeyCode::Char('\\'), CTRL);
        }
        fn mouse(&mut self, kind: MouseEventKind, column: u16, row: u16) {
            self.app.handle(AppEvent::Term(Event::Mouse(MouseEvent { kind, column, row, modifiers: NONE })));
        }
        fn status(&self) -> String {
            self.app.view().status
        }
        fn signal(&mut self, signal: Signal) {
            self.app.handle(AppEvent::Signal(signal));
        }
        /// A limit on `agent` that lifts in an hour.
        fn limit(&mut self, agent: &str) {
            self.signal(Signal::LimitHit {
                agent: agent.into(),
                resets_at: Some(epoch_now() + 3600),
                what: "limit".into(),
            });
        }
        /// Sends a task through the prompt bar and waits until it is typed.
        fn task(&mut self, text: &str, tab: usize) {
            self.open_prompt();
            self.type_text(text);
            self.press(KeyCode::Enter);
            let needle = text.trim_start_matches(|c: char| c == '@' || c.is_alphanumeric()).trim().to_string();
            self.wait("the task to be typed", move |app| app.screen_text(tab).contains(&needle));
        }
        /// Lets the agents fall silent, so none of them counts as busy.
        fn settle(&mut self) {
            self.rest(Duration::from_millis(450));
        }
        /// Lets this much time pass with the app running.
        fn rest(&mut self, long: Duration) {
            let until = Instant::now() + long;
            while Instant::now() < until {
                if let Ok(event) = self.rx.recv_timeout(Duration::from_millis(20)) {
                    self.app.handle(event);
                }
                self.app.tick(Instant::now());
            }
        }
    }

    /// What the fake watcher was told, in order.
    type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    struct FakeWatch(Seen);

    impl SessionWatch for FakeWatch {
        fn agent_starting(&self, spec: &AgentSpec, resume: Option<&str>) -> Vec<String> {
            match resume {
                Some(id) => {
                    self.0.lock().unwrap().push(format!("{} resumes {id}", spec.name));
                    Vec::new()
                }
                None => {
                    self.0.lock().unwrap().push(spec.name.clone());
                    vec!["--session-id".into(), "abc".into()]
                }
            }
        }
    }

    /// A watcher that has the conversation so far to hand on.
    struct Briefing;

    impl SessionWatch for Briefing {
        fn agent_starting(&self, _spec: &AgentSpec, _resume: Option<&str>) -> Vec<String> {
            Vec::new()
        }
        fn brief(&self, reader: &str) -> Option<String> {
            Some(format!(
                "User to one: add rate limiting\none replied: Limiter added, {reader}.\n\nThe whole record is in /p/.alb/transcript.md."
            ))
        }
    }

    /// A watcher that knows the session has no messages in it yet.
    struct EmptySession(Seen);

    impl SessionWatch for EmptySession {
        fn agent_starting(&self, spec: &AgentSpec, resume: Option<&str>) -> Vec<String> {
            FakeWatch(self.0.clone()).agent_starting(spec, resume)
        }
        fn has_conversation(&self, _: &AgentSpec, _: &str) -> Option<bool> {
            Some(false)
        }
    }

    fn watched() -> (Option<Box<dyn SessionWatch>>, Seen) {
        let seen = Seen::default();
        (Some(Box::new(FakeWatch(seen.clone()))), seen)
    }

    #[test]
    fn the_session_watcher_hears_of_every_start_and_can_add_arguments() {
        let (watch, seen) = watched();
        // after -c 'script', bash puts further arguments in $0 and $1
        let agents = vec![bash("one", "echo \"got:$0 $1\"; cat"), bash("two", "cat")];
        let mut rig = Rig::with(agents, watch);
        rig.wait("arguments", |app| app.screen_text(0).contains("got:--session-id abc"));
        assert_eq!(*seen.lock().unwrap(), ["one"]);

        rig.open_prompt();
        rig.type_text("/restart");
        rig.press(KeyCode::Enter);
        assert_eq!(*seen.lock().unwrap(), ["one", "one"], "a restart by hand is a new session");
    }

    #[test]
    fn a_start_up_message_is_shown_in_the_status_line() {
        let mut rig = Rig::echoing();
        rig.app.announce("memory: linked GEMINI.md to AGENTS.md");
        assert_eq!(rig.status(), "memory: linked GEMINI.md to AGENTS.md");
    }

    // ---- quota and handoff ------------------------------------------------

    fn panel(rig: &Rig) -> Option<Vec<String>> {
        match rig.app.view().body {
            Body::Panel(lines) => Some(lines),
            _ => None,
        }
    }

    #[test]
    fn the_usage_command_shows_every_subscription_and_any_key_closes_it() {
        let mut rig = Rig::echoing();
        let window = Window { minutes: 300, used_percent: 75.0, resets_at: epoch_now() + 7800 };
        // the task first: with a quarter left, "one" would not get it
        rig.task("add rate limiting", 0);
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![window] });

        rig.open_prompt();
        rig.type_text("/usage");
        rig.press(KeyCode::Enter);
        let lines = panel(&rig).expect("the dashboard");
        let text = lines.join("\n");
        assert!(lines[0].starts_with("Usage"), "{text}");
        assert!(text.contains("one") && text.contains("█████████░░░   75%"), "{text}");
        assert!(text.contains("two") && text.contains("nothing known yet"), "{text}");
        assert!(text.contains("Tasks sent since alb started: 1 to one"), "{text}");

        rig.press(KeyCode::Char('x'));
        assert!(panel(&rig).is_none(), "any key closes it");
        assert!(
            !rig.app.screen_text(0).contains('x') || rig.app.screen_text(0).matches('x').count() == 0,
            "and is not passed on"
        );
        assert_eq!(rig.app.prompt_text(), "");
    }

    #[test]
    fn the_usage_page_says_where_a_new_task_would_go_and_why() {
        let mut rig = Rig::echoing();
        let window = Window { minutes: 300, used_percent: 95.0, resets_at: epoch_now() + 3630 };
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![window] });
        rig.open_prompt();
        rig.type_text("/usage");
        rig.press(KeyCode::Enter);
        let lines = panel(&rig).expect("the dashboard");
        let text = lines.join("\n");
        let at = lines.iter().position(|line| line.starts_with("A new task")).expect(&text);
        assert_eq!(lines[at], "A new task    build → two (one is 95% used with 1h to go)", "{text}");
        assert_eq!(lines[at + 1], "              plan → two (one is 95% used with 1h to go)", "{text}");
        assert_eq!(lines[at + 2], "              routine → two (one is 95% used with 1h to go)", "{text}");
        assert!(text.contains("A message in a conversation stays with its agent"), "{text}");
    }

    #[test]
    fn the_usage_page_shows_a_pin_as_the_reason() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/pin two");
        rig.press(KeyCode::Enter);
        rig.open_prompt();
        if rig.app.focus() != Focus::Prompt {
            rig.open_prompt();
        }
        rig.type_text("/usage");
        rig.press(KeyCode::Enter);
        let text = panel(&rig).expect("the dashboard").join("\n");
        assert!(text.contains("A new task    build → two (pinned to two)"), "{text}");
    }

    #[test]
    fn ctrl_u_in_the_empty_prompt_bar_opens_the_dashboard() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.key(KeyCode::Char('u'), CTRL);
        assert!(panel(&rig).is_some());
        rig.press(KeyCode::Esc);
        assert!(panel(&rig).is_none());

        // with text in the bar ctrl+u keeps its usual meaning: clear to the start
        rig.open_prompt();
        if rig.app.focus() != Focus::Prompt {
            rig.open_prompt();
        }
        rig.type_text("draft");
        rig.key(KeyCode::Char('u'), CTRL);
        assert_eq!(rig.app.prompt_text(), "");
        assert!(panel(&rig).is_none());
    }

    #[test]
    fn the_dashboard_lists_each_family_of_models_for_agy() {
        let mut rig = Rig::new(vec![bash("agy", "echo agy-ready; cat")]);
        let week = |used| Window { minutes: 10080, used_percent: used, resets_at: epoch_now() + 86_400 };
        rig.signal(Signal::Usage { agent: "agy:gemini".into(), windows: vec![week(100.0)] });
        rig.signal(Signal::Usage { agent: "agy:claude".into(), windows: vec![week(26.0)] });
        rig.open_prompt();
        rig.type_text("/usage");
        rig.press(KeyCode::Enter);
        let text = panel(&rig).unwrap().join("\n");
        assert!(text.contains("agy claude") && text.contains("26%"), "{text}");
        assert!(text.contains("agy gemini") && text.contains("out of quota"), "{text}");
    }

    #[test]
    fn an_agent_that_is_out_of_quota_is_passed_over_and_marked() {
        let mut rig = Rig::echoing();
        rig.limit("one");
        assert_eq!(rig.app.view().tabs[0].health, Health::Cooling);
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 1);
        assert!(rig.status().starts_with("› build → two (one is out of quota for another "), "{}", rig.status());
    }

    #[test]
    fn a_login_problem_marks_the_agent_and_work_goes_elsewhere() {
        let mut rig = Rig::echoing();
        rig.signal(Signal::LoginNeeded { agent: "one".into() });
        assert_eq!(rig.app.view().tabs[0].health, Health::NeedsLogin);
        assert!(rig.status().contains("one needs you to sign in again"), "{}", rig.status());
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → two (one needs you to sign in again)");
    }

    #[test]
    fn a_reply_from_the_agent_clears_its_trouble() {
        let mut rig = Rig::echoing();
        rig.limit("one");
        rig.signal(Signal::Working { agent: "one".into() });
        assert_eq!(rig.app.view().tabs[0].health, Health::Ok);
    }

    #[test]
    fn known_usage_is_shown_and_an_agent_that_is_nearly_out_gives_way() {
        let mut rig = Rig::echoing();
        let window = Window { minutes: 300, used_percent: 95.0, resets_at: epoch_now() + 3630 };
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![window] });
        assert_eq!(ui::usage_words(&rig.app.view().usage[0]), "one █ 95%");
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → two (one is 95% used with 1h to go)");
    }

    #[test]
    fn quota_about_to_reset_unused_gets_the_work_first() {
        // most of two's week would be lost tomorrow; one has a week to go
        let mut rig = Rig::echoing();
        let day = 24 * 3600;
        let fresh = Window { minutes: 10080, used_percent: 10.0, resets_at: epoch_now() + 6 * day + 30 };
        let expiring = Window { minutes: 10080, used_percent: 20.0, resets_at: epoch_now() + day + 30 };
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![fresh] });
        rig.signal(Signal::Usage { agent: "two".into(), windows: vec![expiring] });
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → two (two is 20% used with 1d to go)");
    }

    #[test]
    fn a_limit_in_the_middle_of_a_task_hands_it_to_the_next_agent() {
        let mut rig = Rig::echoing();
        rig.task("add rate limiting", 0);
        rig.limit("one");
        let status = rig.status();
        assert!(status.starts_with("⚠ one hit its limit · handing over to two in "), "{status}");
        assert!(status.ends_with("Esc cancels"), "{status}");
        assert_eq!(rig.app.active(), 0, "nothing moves during the wait");

        rig.wait("the handoff", |app| app.screen_text(1).contains("taking over"));
        assert_eq!(rig.app.active(), 1);
        assert_eq!(rig.status(), "› handoff → two (one hit its limit)");
        rig.wait("the request to arrive", |app| app.screen_text(1).contains("add rate limiting"));
        let typed = rig.app.screen_text(1);
        assert!(typed.contains("another coding agent (one), which hit its usage limit"), "{typed}");
        assert!(typed.contains("git status"), "{typed}");
    }

    #[test]
    fn a_handoff_takes_the_conversation_along_and_leads_with_the_request() {
        let agents = vec![bash("one", "echo one-ready; cat"), bash("two", "echo two-ready; cat")];
        let mut rig = Rig::with(agents, Some(Box::new(Briefing)));
        rig.wait("first agent to be ready", |app| app.screen_text(0).contains("one-ready"));
        rig.task("add rate limiting", 0);
        rig.limit("one");
        rig.wait("the handoff", |app| app.screen_text(1).contains("taking over"));
        rig.wait("all of it to arrive", |app| app.screen_text(1).contains("check git status"));
        let typed = rig.app.screen_text(1);
        let request = typed.find("add rate limiting").expect("the request");
        let note =
            typed.find("(alb: this continues a conversation held in another coding agent (one)").expect("the note");
        assert!(request < note, "what was asked comes first, as in any other message:\n{typed}");
        assert!(typed.contains("one replied: Limiter added, two."), "{typed}");
        assert!(!typed.contains("state.md"), "nothing has to be looked up first:\n{typed}");
    }

    #[test]
    fn the_app_asks_to_be_woken_in_time_for_a_pending_handoff() {
        // the real main loop sleeps until `next_deadline`; with nothing else
        // going on, a handoff nobody wakes up for would never happen
        let mut rig = Rig::echoing();
        rig.task("add rate limiting", 0);
        rig.settle();
        assert_eq!(rig.app.next_deadline(), None, "idle before the limit");
        rig.limit("one");
        let wake = rig.app.next_deadline().expect("a pending handoff needs a wake-up");
        assert!(wake <= Instant::now() + quick().handoff_delay, "woken no later than the handoff is due");
    }

    #[test]
    fn escape_cancels_a_handoff_that_has_not_happened_yet() {
        let mut rig = Rig::echoing();
        rig.task("add rate limiting", 0);
        rig.limit("one");
        rig.press(KeyCode::Esc);
        assert!(rig.status().contains("handoff cancelled"), "{}", rig.status());
        rig.settle();
        assert!(!rig.app.is_running(1), "the other agent was never started");
        assert_eq!(rig.app.active(), 0);
        assert!(!rig.app.screen_text(0).contains("^["), "the Esc was for alb, not for the agent");
    }

    #[test]
    fn a_limit_on_an_agent_nobody_was_using_moves_nothing() {
        let mut rig = Rig::echoing();
        rig.limit("two");
        assert_eq!(rig.app.view().tabs[1].health, Health::Cooling);
        assert!(!rig.status().contains("handing over"), "{}", rig.status());
    }

    #[test]
    fn with_no_other_agent_the_task_stays_and_the_user_is_told() {
        let mut rig = Rig::new(vec![bash("solo", "echo solo-ready; cat")]);
        rig.wait("agent", |app| app.screen_text(0).contains("solo-ready"));
        rig.task("add rate limiting", 0);
        rig.limit("solo");
        assert_eq!(rig.status(), "⚠ solo hit its limit · no other agent can take over");
    }

    #[test]
    fn a_pinned_agent_that_runs_out_keeps_its_task_until_unpinned() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/pin one");
        rig.press(KeyCode::Enter);
        rig.task("add rate limiting", 0);
        rig.limit("one");
        assert_eq!(rig.status(), "⚠ one hit its limit · pinned to one, so nothing was moved · /unpin lets alb move it");
    }

    #[test]
    fn the_user_is_told_when_an_agent_comes_back() {
        let mut rig = Rig::echoing();
        rig.signal(Signal::LimitHit { agent: "two".into(), resets_at: Some(epoch_now() + 1), what: "limit".into() });
        assert_eq!(rig.app.view().tabs[1].health, Health::Cooling);
        rig.wait("the reset", |app| app.view().tabs[1].health == Health::Ok);
        assert_eq!(rig.status(), "↺ two is available again");
    }

    #[test]
    fn what_is_known_about_quota_survives_a_restart_of_alb() {
        let dir = crate::workspace::testdir::TestDir::new("state");
        let file = dir.path().join("state.json");
        let build = |file: &std::path::Path| {
            let (tx, rx) = sync_channel(1024);
            let agents = vec![bash("one", "cat"), bash("two", "cat")];
            let names: Vec<String> = agents.iter().map(|a| a.name.clone()).collect();
            let cfg = Config {
                agents,
                mouse: true,
                scrollback: 100,
                memory: false,
                claude_usage: false,
                router: Router::default().for_agents(&names),
                auto: false,
            };
            let env = Env {
                colors: HostColors::default(),
                cwd: std::env::temp_dir(),
                plans_dir: dir.path().join("plans"),
                watch: None,
                repo_root: None,
                state_file: Some(file.to_path_buf()),
                history_file: None,
            };
            (App::new(cfg, 80, 24, env, tx), rx)
        };
        let (mut first, _rx) = build(&file);
        first.handle(AppEvent::Signal(Signal::LimitHit {
            agent: "two".into(),
            resets_at: Some(epoch_now() + 3600),
            what: "x".into(),
        }));
        drop(first);
        let (second, _rx2) = build(&file);
        assert_eq!(second.view().tabs[1].health, Health::Cooling);
    }

    #[test]
    fn a_snapshot_of_the_project_is_taken_before_a_handoff() {
        let dir = crate::workspace::testdir::TestDir::new("handoff");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("work.txt"), "half done\n").unwrap();

        let (tx, rx) = sync_channel(1024);
        let agents = vec![bash("one", "echo one-ready; cat"), bash("two", "echo two-ready; cat")];
        let names: Vec<String> = agents.iter().map(|a| a.name.clone()).collect();
        let cfg = Config {
            agents,
            mouse: true,
            scrollback: 100,
            memory: false,
            claude_usage: false,
            router: Router::default().for_agents(&names),
            auto: false,
        };
        let env = Env {
            colors: HostColors::default(),
            cwd: repo.clone(),
            plans_dir: dir.path().join("data/plans"),
            watch: None,
            repo_root: Some(repo.clone()),
            state_file: None,
            history_file: None,
        };
        let mut app = App::new(cfg, 80, 24, env, tx);
        app.set_timing(quick());
        let mut rig = Rig { app, rx, plans: dir.path().join("data/plans") };
        rig.wait("first agent", |app| app.screen_text(0).contains("one-ready"));
        rig.task("add rate limiting", 0);
        rig.limit("one");
        rig.wait("the handoff", |app| app.screen_text(1).contains("taking over"));

        let refs = git(&["for-each-ref", "--format=%(refname)", "refs/alb/checkpoints"]);
        assert_eq!(refs.lines().count(), 1, "{refs}");
        assert_eq!(git(&["show", &format!("{refs}:work.txt")]), "half done");
        assert!(rig.status().starts_with("› handoff → two (one hit its limit · snapshot "), "{}", rig.status());
        assert_eq!(git(&["status", "--porcelain"]), "?? work.txt", "the user's own git state is untouched");
    }

    #[test]
    fn a_limit_on_agys_gemini_models_leaves_its_claude_models_in_the_running() {
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let agy = "echo \"args: $*\"; printf '%s\\n' '──────────────────────────────' '> ' '──────────────────────────────'; read line; echo '⚠ Individual quota reached. Please upgrade your subscription. Resets in 2h.'; cat";
        let mut rig = Rig::new(vec![bash("codex", "echo codex-ready; cat"), fake_cli(dir.path(), "agy", agy)]);
        rig.wait("codex", |app| app.screen_text(0).contains("codex-ready"));
        // a routine task for agy runs on its small Gemini model
        rig.open_prompt();
        rig.type_text("@agy rename foo to bar");
        rig.press(KeyCode::Enter);
        rig.wait("agy on gemini", |app| app.screen_text(1).contains("args: --model gemini-4-hydrogen-low"));
        rig.wait("the limit to be noticed", |app| app.view().tabs[1].health == Health::Cooling);
        rig.wait("the handoff", |app| app.screen_text(0).contains("rename foo to bar"));

        // building is a different family through agy, and still open
        rig.settle();
        rig.open_prompt();
        rig.type_text("implement the parser");
        rig.press(KeyCode::Enter);
        assert!(rig.status().starts_with("› build → agy"), "{}", rig.status());
        // routine work has only the Gemini family in agy, so it goes elsewhere
        rig.settle();
        rig.open_prompt();
        rig.type_text("fix the typo");
        rig.press(KeyCode::Enter);
        assert!(rig.status().starts_with("› routine → codex (agy is out of gemini quota"), "{}", rig.status());
    }

    #[test]
    fn a_limit_notice_on_the_screen_of_agy_is_noticed_and_acted_on() {
        // agy leaves no readable log, so its screen is the only source
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let agy = "printf '%s\\n' '──────────────────────────────' '> ' '──────────────────────────────'; read line; echo '⚠ Individual quota reached. Please upgrade your subscription. Resets in 2h.'; cat";
        // named codex so the built-in routes have somewhere to go after agy
        let mut rig = Rig::new(vec![fake_cli(dir.path(), "agy", agy), bash("codex", "echo codex-ready; cat")]);
        rig.wait("agy", |app| app.screen_text(0).contains("> "));
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        rig.wait("agy to be marked", |app| app.view().tabs[0].health == Health::Cooling);
        rig.wait("the handoff", |app| app.screen_text(1).contains("add rate limiting"));
        assert!(rig.status().starts_with("› handoff → codex (agy hit its limit"), "{}", rig.status());
    }

    #[test]
    fn only_the_first_agent_starts_at_launch() {
        let rig = Rig::echoing();
        assert!(rig.app.is_running(0));
        assert!(!rig.app.is_running(1));
        assert_eq!(rig.app.focus(), Focus::Agent);
    }

    #[test]
    fn typing_goes_straight_to_the_agent_on_screen() {
        let mut rig = Rig::echoing();
        rig.type_text("hi there");
        rig.press(KeyCode::Enter);
        // once echoed by the terminal as typed, once printed back by cat
        rig.wait("the echo", |app| app.screen_text(0).matches("hi there").count() == 2);
    }

    #[test]
    fn ctrl_backslash_moves_typing_to_the_prompt_bar_and_back() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        assert_eq!(rig.app.focus(), Focus::Prompt);
        rig.type_text("abc");
        assert_eq!(rig.app.prompt_text(), "abc");
        assert!(!rig.app.screen_text(0).contains("abc"));
        // legacy terminals report the same key as ctrl+4
        rig.key(KeyCode::Char('4'), CTRL);
        assert_eq!(rig.app.focus(), Focus::Agent);
    }

    #[test]
    fn escape_leaves_the_prompt_bar_without_sending() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("draft");
        rig.press(KeyCode::Esc);
        assert_eq!(rig.app.focus(), Focus::Agent);
        assert_eq!(rig.app.prompt_text(), "draft");
    }

    #[test]
    fn a_task_from_the_prompt_bar_is_sent_to_the_running_agent() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.focus(), Focus::Agent);
        assert_eq!(rig.app.prompt_text(), "");
        rig.wait("the task to be entered", |app| app.screen_text(0).matches("add rate limiting").count() == 2);
    }

    #[test]
    fn a_task_for_an_agent_that_is_not_up_is_typed_once_its_screen_settles() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("@two fix the tests");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 1);
        assert!(rig.app.is_running(1));
        assert_eq!(rig.app.focus(), Focus::Agent);
        assert_eq!(rig.app.prompt_text(), "");
        assert!(!rig.app.screen_text(1).contains("fix the tests"), "nothing is typed the moment it starts");
        rig.wait("the task to be entered", |app| app.screen_text(1).matches("fix the tests").count() == 2);
        let screen = rig.app.screen_text(1);
        assert!(screen.find("two-ready").unwrap() < screen.find("fix the tests").unwrap(), "{screen}");
    }

    #[test]
    fn a_task_comes_back_to_the_prompt_bar_when_the_agent_never_gets_ready() {
        let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), bash("mute", "sleep 600")]);
        rig.wait("first agent", |app| app.screen_text(0).contains("one-ready"));
        rig.app.set_timing(Timing { ready_timeout: Duration::from_millis(400), ..quick() });
        rig.open_prompt();
        rig.type_text("@mute do the thing");
        rig.press(KeyCode::Enter);
        rig.wait("alb to give up", |app| app.focus() == Focus::Prompt);
        assert_eq!(rig.app.prompt_text(), "do the thing");
        assert!(rig.status().contains("not at its input box"), "{}", rig.status());
    }

    #[test]
    fn a_new_task_goes_to_the_first_choice_and_the_status_line_says_why() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 0);
        assert_eq!(rig.status(), "› build → one (first choice for build work)");
        rig.wait("the task", |app| app.screen_text(0).matches("add rate limiting").count() == 2);
    }

    #[test]
    fn an_agent_that_could_not_start_is_skipped_and_named_in_the_reason() {
        let mut ghost = bash("ghost", "");
        ghost.command = "alb-no-such-program".into();
        let mut rig = Rig::new(vec![ghost, bash("two", "echo two-ready; cat")]);
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 1);
        assert_eq!(rig.status(), "› build → two (ghost could not start)");
        rig.wait("the task", |app| app.screen_text(1).matches("add rate limiting").count() == 2);
    }

    #[test]
    fn a_pin_sends_every_task_to_one_agent_until_it_is_lifted() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/pin two");
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("pinned to two"), "{}", rig.status());
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 1);
        assert_eq!(rig.status(), "› build → two (pinned to two)");

        rig.open_prompt();
        rig.type_text("/unpin");
        rig.press(KeyCode::Enter);
        rig.open_prompt();
        rig.type_text("implement the parser");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 0);
    }

    #[test]
    fn pinning_an_agent_that_does_not_exist_is_refused() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/pin nine");
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("no agent called nine"), "{}", rig.status());
    }

    #[test]
    fn an_agent_slash_command_goes_to_the_agent_on_screen_untouched() {
        let mut rig = Rig::echoing();
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        rig.wait("second agent", |app| app.screen_text(1).contains("two-ready"));
        rig.open_prompt();
        rig.type_text("/compact now");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 1, "a command is for the agent in view, not for the router");
        rig.wait("the command", |app| app.screen_text(1).matches("/compact now").count() == 2);
    }

    #[test]
    fn claude_is_started_on_the_model_the_route_names() {
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), fake_cli(dir.path(), "claude", CLAUDE_BOX)]);
        rig.open_prompt();
        rig.type_text("@claude add rate limiting");
        rig.press(KeyCode::Enter);
        rig.wait("the task", |app| app.screen_text(1).matches("add rate limiting").count() == 2);
        let screen = rig.app.screen_text(1);
        assert!(screen.contains("args: --model sonnet"), "{screen}");
        assert!(!screen.contains("/model"), "the model was set at launch, no switch needed: {screen}");
        assert_eq!(rig.app.view().tabs[1].name, "claude·sonnet");
        assert_eq!(rig.status(), "› build → claude·sonnet (you asked for claude)");
    }

    #[test]
    fn a_running_claude_changes_model_by_resuming_its_own_session() {
        // Claude Code's /model command would rewrite the user's saved
        // default and asks for confirmation; a resume with --model does not.
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let (watch, seen) = watched();
        let mut rig = Rig::with(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        assert!(rig.app.screen_text(0).contains("args: --session-id abc"), "{}", rig.app.screen_text(0));
        assert_eq!(rig.app.view().tabs[0].name, "claude", "started by hand, on its own default model");
        rig.type_text("hello");
        rig.press(KeyCode::Enter);
        rig.settle();

        rig.open_prompt();
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(
            rig.status(),
            "› routine → claude·haiku (first choice for routine work · same conversation, now on haiku)"
        );
        rig.wait("the task", |app| app.screen_text(0).matches("fix the typo in the readme").count() == 2);
        let screen = rig.app.screen_text(0);
        assert!(screen.contains("args: --model haiku --resume abc"), "{screen}");
        assert!(!screen.contains("/model"), "{screen}");
        assert_eq!(rig.app.view().tabs[0].name, "claude·haiku");
        assert_eq!(*seen.lock().unwrap(), ["claude", "claude resumes abc"]);

        // same model again: nothing is restarted
        rig.settle();
        rig.open_prompt();
        rig.type_text("rename foo to bar");
        rig.press(KeyCode::Enter);
        rig.wait("the task", |app| app.screen_text(0).matches("rename foo to bar").count() == 2);
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(rig.app.screen_text(0).contains("fix the typo"), "the screen of the same process is still there");
    }

    #[test]
    fn a_claude_nobody_has_talked_to_yet_simply_starts_over_on_the_new_model() {
        // there is no conversation to keep, and an empty session cannot be resumed
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let (watch, seen) = watched();
        let mut rig = Rig::with(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.settle();
        rig.open_prompt();
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› routine → claude·haiku (first choice for routine work · started on haiku)");
        rig.wait("the task", |app| app.screen_text(0).matches("fix the typo in the readme").count() == 2);
        assert!(rig.app.screen_text(0).contains("args: --model haiku --session-id abc"), "{}", rig.app.screen_text(0));
        assert_eq!(*seen.lock().unwrap(), ["claude", "claude"], "a new session, not a resume");
    }

    #[test]
    fn a_session_with_no_messages_in_it_is_started_afresh_not_resumed() {
        // Claude Code refuses to resume a session nothing was said in:
        // "No conversation found with session ID"
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let seen = Seen::default();
        let watch: Option<Box<dyn SessionWatch>> = Some(Box::new(EmptySession(seen.clone())));
        let mut rig = Rig::with(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        // typed and sent, but Claude Code took it for nothing: an empty line
        rig.press(KeyCode::Enter);
        rig.settle();
        rig.open_prompt();
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› routine → claude·haiku (first choice for routine work · started on haiku)");
        rig.wait("the task", |app| app.screen_text(0).contains("fix the typo in the readme"));
        assert_eq!(*seen.lock().unwrap(), ["claude", "claude"], "a new session, not a resume");
    }

    #[test]
    fn keys_passed_on_to_the_agent_do_not_make_a_conversation() {
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let (watch, seen) = watched();
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.press(KeyCode::BackTab);
        rig.press(KeyCode::Esc);
        rig.settle();
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› routine → claude·haiku (first choice for routine work · started on haiku)");
        assert_eq!(*seen.lock().unwrap(), ["claude", "claude"], "a new session, not a resume");
    }

    #[test]
    fn a_model_fixed_in_the_config_is_never_changed() {
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let (watch, seen) = watched();
        let mut spec = fake_cli(dir.path(), "claude", CLAUDE_BOX);
        spec.args = vec!["--model".into(), "opus".into()];
        let mut rig = Rig::with(vec![spec], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.settle();
        rig.open_prompt();
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(
            rig.status(),
            "› routine → claude (first choice for routine work · model not changed: the config fixes its model)"
        );
        rig.wait("the task", |app| app.screen_text(0).matches("fix the typo in the readme").count() == 2);
        assert_eq!(seen.lock().unwrap().len(), 1, "not restarted");
    }

    #[test]
    fn a_claude_session_alb_cannot_name_keeps_its_model() {
        // without a session id there is nothing safe to resume
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let mut rig = Rig::new(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)]);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.type_text("hello");
        rig.press(KeyCode::Enter);
        rig.settle();
        rig.open_prompt();
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(
            rig.status(),
            "› routine → claude (first choice for routine work · model not changed: alb cannot name this session)"
        );
        rig.wait("the task", |app| app.screen_text(0).matches("fix the typo in the readme").count() == 2);
        assert_eq!(rig.app.screen_text(0).matches("args:").count(), 1, "not restarted");
        assert_eq!(rig.app.view().tabs[0].name, "claude");
    }

    #[test]
    fn a_claude_that_is_in_the_middle_of_something_is_not_restarted() {
        // keeps redrawing one spot, the way a working CLI animates a spinner
        let busy = "echo \"args: $*\"; printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; (while true; do printf '\\0337\\033[1;40H*\\0338'; sleep 0.05; done) & cat";
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let (watch, seen) = watched();
        let mut rig = Rig::with(vec![fake_cli(dir.path(), "claude", busy)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.type_text("hello");
        rig.press(KeyCode::Enter);
        rig.open_prompt();
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(
            rig.status(),
            "› routine → claude (first choice for routine work · model not changed: claude is busy)"
        );
        rig.wait("the task", |app| app.screen_text(0).contains("fix the typo in the readme"));
        assert_eq!(*seen.lock().unwrap(), ["claude"], "a restart would have thrown away the work in progress");
    }

    #[test]
    fn naming_a_model_overrides_the_route_for_one_task() {
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let (watch, _) = watched();
        let mut rig = Rig::with(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.type_text("hello");
        rig.press(KeyCode::Enter);
        rig.settle();
        rig.open_prompt();
        rig.type_text("@haiku add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → claude·haiku (you asked for haiku · same conversation, now on haiku)");
        rig.wait("the restart", |app| app.screen_text(0).contains("args: --model haiku --resume abc"));
    }

    #[test]
    fn nothing_is_typed_into_a_cli_that_is_asking_a_question() {
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let question = "printf '%s\\n' ' Do you trust this folder?' ' ❯ No, exit' '   Yes, I trust this folder' ' Enter to confirm'; read answer; echo \"ANSWERED:$answer\"; cat";
        let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), fake_cli(dir.path(), "claude", question)]);
        rig.app.set_timing(Timing { ready_timeout: Duration::from_millis(700), ..quick() });
        rig.open_prompt();
        rig.type_text("@claude add rate limiting");
        rig.press(KeyCode::Enter);
        // on a busy machine the question can take longer to appear than alb waits
        rig.wait("the question", |app| app.screen_text(1).contains("Do you trust this folder?"));
        rig.wait("alb to give up", |app| app.focus() == Focus::Prompt);
        assert_eq!(rig.app.prompt_text(), "add rate limiting");
        let screen = rig.app.screen_text(1);
        assert!(!screen.contains("ANSWERED"), "the question must be left for the user: {screen}");
        assert!(!screen.contains("add rate limiting"), "{screen}");
    }

    /// Writes a plan file when asked to plan, and says so when told to build.
    const PLANNER: &str = r#"echo planner-ready
while IFS= read -r line; do
  case "$line" in
    *"Write the plan to "*) p="${line#*Write the plan to }"; p="${p%%, then stop*}"; mkdir -p "$(dirname "$p")"; echo "1. do it" > "$p"; echo plan-written ;;
    *approved*) echo building-now ;;
  esac
done"#;

    fn plan_until_approval(rig: &mut Rig) {
        rig.wait("planner", |app| app.screen_text(0).contains("planner-ready"));
        rig.open_prompt();
        rig.type_text("plan the cache layer");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› plan → planner (first choice for plan work)");
        rig.wait("the plan to be ready", |app| app.view().status.contains("Enter builds it"));
    }

    #[test]
    fn a_plan_waits_for_approval_and_is_then_built_in_the_same_session() {
        let mut rig = Rig::new(vec![bash("planner", PLANNER)]);
        plan_until_approval(&mut rig);
        assert_eq!(rig.app.focus(), Focus::Prompt, "the user is asked, not the agent");
        assert_eq!(
            rig.status(),
            "✓ plan saved to plans/plan-the-cache-layer.md · Enter builds it · n stops · e to edit"
        );
        let saved: Vec<_> = std::fs::read_dir(&rig.plans).unwrap().flatten().collect();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].file_name().to_string_lossy(), "plan-the-cache-layer.md");
        assert!(!rig.app.screen_text(0).contains("building-now"), "nothing is built before approval");

        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.focus(), Focus::Agent);
        assert_eq!(rig.status(), "› build → planner (same session, keeps the context)");
        rig.wait("the build to start", |app| app.screen_text(0).contains("building-now"));
    }

    #[test]
    fn a_plan_that_is_turned_down_is_not_built() {
        let mut rig = Rig::new(vec![bash("planner", PLANNER)]);
        plan_until_approval(&mut rig);
        rig.press(KeyCode::Char('n'));
        assert_eq!(rig.app.focus(), Focus::Agent);
        assert!(rig.status().contains("nothing was built"), "{}", rig.status());
        rig.open_prompt();
        rig.press(KeyCode::Enter);
        std::thread::sleep(Duration::from_millis(200));
        rig.wait("quiet", |_| true);
        assert!(!rig.app.screen_text(0).contains("building-now"));
    }

    #[test]
    fn other_keys_do_nothing_while_a_plan_waits_for_approval() {
        let mut rig = Rig::new(vec![bash("planner", PLANNER)]);
        plan_until_approval(&mut rig);
        rig.type_text("xyz");
        assert_eq!(rig.app.prompt_text(), "");
        assert!(rig.app.view().status.contains("Enter builds it"));
        rig.press(KeyCode::Char('e'));
        assert!(rig.status().contains("plan-the-cache-layer.md"), "{}", rig.status());
    }

    #[test]
    fn a_second_plan_with_the_same_words_gets_its_own_file() {
        let mut rig = Rig::new(vec![bash("planner", PLANNER)]);
        plan_until_approval(&mut rig);
        rig.press(KeyCode::Char('n'));
        rig.open_prompt();
        rig.type_text("plan the cache layer");
        rig.press(KeyCode::Enter);
        rig.wait("the second plan", |app| app.view().status.contains("Enter builds it"));
        let mut names: Vec<String> = std::fs::read_dir(&rig.plans)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["plan-the-cache-layer-2.md", "plan-the-cache-layer.md"]);
    }

    #[test]
    fn tab_in_the_empty_prompt_bar_shows_the_next_agent_and_hands_typing_to_it() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.press(KeyCode::Tab);
        assert_eq!(rig.app.active(), 1);
        assert!(rig.app.is_running(1));
        assert_eq!(rig.app.focus(), Focus::Agent);
        rig.open_prompt();
        rig.key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(rig.app.active(), 0);
    }

    #[test]
    fn tab_keeps_a_half_written_task_in_the_prompt_bar() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("draft");
        rig.press(KeyCode::Tab);
        assert_eq!(rig.app.active(), 1);
        assert_eq!(rig.app.focus(), Focus::Prompt);
        assert_eq!(rig.app.prompt_text(), "draft");
    }

    #[test]
    fn alt_digit_switches_agents() {
        let mut rig = Rig::echoing();
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(rig.app.active(), 1);
        rig.key(KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(rig.app.active(), 0);
        // there is no ninth agent, so the key belongs to the program
        rig.key(KeyCode::Char('9'), KeyModifiers::ALT);
        assert_eq!(rig.app.active(), 0);
    }

    #[test]
    fn function_keys_belong_to_the_agent() {
        // codex opens its warnings with F2
        let mut rig = Rig::new(vec![bash("fkeys", "echo ready; cat -v"), bash("two", "cat")]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        rig.press(KeyCode::F(2));
        assert_eq!(rig.app.active(), 0);
        rig.wait("the key", |app| app.screen_text(0).contains("^[OQ"));
    }

    #[test]
    fn tab_command_accepts_a_name_or_a_number() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/tab two");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 1);
        rig.open_prompt();
        rig.type_text("/tab 1");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 0);
        rig.open_prompt();
        rig.type_text("/tab nine");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 0);
        assert!(rig.status().contains("nine"), "{}", rig.status());
    }

    #[test]
    fn clicking_a_tab_shows_that_agent() {
        let mut rig = Rig::echoing();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| rig.app.draw(f)).unwrap();
        // " one ● │ two ○ " : column 10 is inside the second label
        rig.mouse(MouseEventKind::Down(MouseButton::Left), 10, 0);
        assert_eq!(rig.app.active(), 1);
    }

    #[test]
    fn an_agent_that_exits_is_started_again_with_enter() {
        let mut rig = Rig::new(vec![bash("once", "echo run-$$; read line")]);
        rig.wait("first run", |app| app.screen_text(0).contains("run-"));
        let first = rig.app.screen_text(0);
        rig.press(KeyCode::Enter);
        rig.wait("exit", |app| !app.is_running(0));
        assert!(rig.status().contains("exited"), "{}", rig.status());

        rig.press(KeyCode::Char('x'));
        assert!(!rig.app.is_running(0), "only Enter restarts");
        rig.press(KeyCode::Enter);
        rig.wait("second run", |app| app.is_running(0) && app.screen_text(0).contains("run-"));
        assert_ne!(rig.app.screen_text(0), first, "a new process has a new pid");
    }

    #[test]
    fn a_missing_program_is_explained_instead_of_showing_an_empty_screen() {
        let mut spec = bash("ghost", "");
        spec.command = "alb-no-such-program".into();
        let rig = Rig::new(vec![spec]);
        assert!(!rig.app.is_running(0));
        match rig.app.view().body {
            Body::Message(text) => assert!(text.contains("alb-no-such-program"), "{text}"),
            _ => panic!("expected a message"),
        }
    }

    #[test]
    fn quitting_from_the_prompt_bar_needs_ctrl_c_twice() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.key(KeyCode::Char('c'), CTRL);
        assert!(!rig.app.should_quit());
        assert!(rig.status().contains("again"), "{}", rig.status());
        rig.key(KeyCode::Char('c'), CTRL);
        assert!(rig.app.should_quit());
    }

    /// A stand-in claude that says so when ctrl+c reaches it, and lives on.
    const HEARS_CTRL_C: &str = "trap 'echo GOT-INT' INT; printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; while :; do read -r line && echo \"$line\"; done";

    #[test]
    fn ctrl_c_twice_quits_alb_when_typing_goes_straight_to_the_agent() {
        // after ctrl+\ the keys are the agent's. Its own answer to a
        // second ctrl+c is to exit, which would leave alb open on a dead
        // tab: the second press is alb's instead.
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, HEARS_CTRL_C);
        rig.key(KeyCode::Char('\\'), CTRL);
        assert_eq!(rig.app.focus(), Focus::Agent);

        rig.key(KeyCode::Char('c'), CTRL);
        assert!(!rig.app.should_quit());
        assert!(rig.status().contains("ctrl+c again to quit alb"), "{}", rig.status());
        rig.wait("the first ctrl+c to reach the agent", |app| app.screen_text(0).contains("GOT-INT"));

        rig.key(KeyCode::Char('c'), CTRL);
        assert!(rig.app.should_quit());
        rig.settle();
        assert_eq!(rig.app.screen_text(0).matches("GOT-INT").count(), 1, "the second one is not passed on");
    }

    /// A stand-in claude that opens on a question, with no input box.
    const ASKS_AND_HEARS_CTRL_C: &str = "trap 'echo GOT-INT' INT; printf '%s\\n' ' Allow this command?' ' ❯ 1. Yes' '   2. No'; while :; do read -r line; done";

    #[test]
    fn ctrl_c_twice_quits_alb_while_the_agent_is_asking_something() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", ASKS_AND_HEARS_CTRL_C)], None);
        rig.wait("alb to see the question", |app| !app.view().prompt_focused);

        rig.key(KeyCode::Char('c'), CTRL);
        assert!(!rig.app.should_quit());
        assert!(rig.status().contains("ctrl+c again to quit alb"), "{}", rig.status());
        rig.wait("the first ctrl+c to reach the agent", |app| app.screen_text(0).contains("GOT-INT"));
        rig.key(KeyCode::Char('c'), CTRL);
        assert!(rig.app.should_quit());
    }

    #[test]
    fn ctrl_c_twice_long_apart_is_two_single_presses() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, HEARS_CTRL_C);
        rig.key(KeyCode::Char('\\'), CTRL);
        rig.key(KeyCode::Char('c'), CTRL);
        // any other key in between: the user went on with something else
        rig.key(KeyCode::Char('x'), KeyModifiers::NONE);
        rig.key(KeyCode::Char('c'), CTRL);
        assert!(!rig.app.should_quit());
    }

    #[test]
    fn ctrl_c_in_a_program_alb_cannot_read_is_that_programs_alone() {
        // a shell in a tab: ctrl+c twice there stops a command, it does
        // not mean "leave alb"
        let mut rig = Rig::echoing();
        assert_eq!(rig.app.focus(), Focus::Agent);
        rig.key(KeyCode::Char('c'), CTRL);
        rig.key(KeyCode::Char('c'), CTRL);
        assert!(!rig.app.should_quit());
    }

    #[test]
    fn ctrl_c_with_text_in_the_prompt_bar_only_clears_it() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("oops");
        rig.key(KeyCode::Char('c'), CTRL);
        assert_eq!(rig.app.prompt_text(), "");
        assert!(!rig.app.should_quit());
    }

    #[test]
    fn quit_command_quits() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/quit");
        rig.press(KeyCode::Enter);
        assert!(rig.app.should_quit());
    }

    #[test]
    fn a_loop_is_refused_when_no_agent_can_run_in_the_background() {
        // plain programs have no headless mode alb knows of
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/loop every 10m: run tests");
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("no agent here can run in the background"), "{}", rig.status());
        assert!(!rig.app.screen_text(0).contains("/loop"), "and the command is never typed into an agent");
    }

    /// A fake claude: `-p <task>` runs headless and exits; otherwise it shows an input box.
    fn headless_claude(dir: &std::path::Path, headless: &str) -> AgentSpec {
        let body = format!("if [ \"$1\" = \"-p\" ]; then {headless}; fi\n{CLAUDE_BOX}");
        fake_cli(dir, "claude", &body)
    }

    fn loops_panel(rig: &mut Rig) -> String {
        rig.open_prompt();
        if rig.app.focus() != Focus::Prompt {
            rig.open_prompt();
        }
        rig.type_text("/loops");
        rig.press(KeyCode::Enter);
        let text = panel(rig).expect("the loops panel").join("\n");
        rig.press(KeyCode::Esc);
        text
    }

    fn loop_rig(dir: &crate::workspace::testdir::TestDir, headless: &str) -> Rig {
        let mut rig = Rig::new(vec![headless_claude(dir.path(), headless)]);
        rig.app.set_timing(Timing { loop_min: Duration::ZERO, ..quick() });
        // The whole input box, down to the rule that closes it: a test
        // that compares the screen later must not start from half of it.
        rig.wait("claude", |app| {
            let screen = app.screen_text(0);
            screen.contains("❯") && screen.trim_end().ends_with('─')
        });
        rig
    }

    #[test]
    fn a_loop_runs_the_task_headless_again_and_again_without_touching_the_tab() {
        let dir = crate::workspace::testdir::TestDir::new("loop");
        let mut rig = loop_rig(&dir, "echo \"headless ran: $2 [$3 $4]\"; exit 0");
        let before = rig.app.screen_text(0);
        rig.open_prompt();
        rig.type_text("/loop every 1s: run the tests");
        rig.press(KeyCode::Enter);
        assert!(rig.status().starts_with("L1 started · every 1s"), "{}", rig.status());
        assert_eq!(rig.app.focus(), Focus::Agent);

        rig.wait("the first run to finish", |app| app.loop_runs("L1") >= 1 && !app.loop_running("L1"));
        let log = std::fs::read_to_string(rig.plans.parent().unwrap().join("jobs/L1/run-1.log")).unwrap();
        assert_eq!(log.trim(), "headless ran: run the tests [--model sonnet]");
        let text = loops_panel(&mut rig);
        assert!(text.contains("L1") && text.contains("every 1s") && text.contains("claude·sonnet"), "{text}");
        // on a slow machine the next run may already be under way
        assert!(text.contains("  ok  ") || text.contains("  running"), "{text}");
        assert!(text.contains("run the tests"), "{text}");

        rig.wait("a second run", |app| app.loop_runs("L1") >= 2);
        assert_eq!(rig.app.screen_text(0), before, "the interactive tab was never typed into");
        assert_eq!(rig.app.active(), 0);
    }

    #[test]
    fn a_stopped_loop_does_not_run_again() {
        let dir = crate::workspace::testdir::TestDir::new("loop");
        let mut rig = loop_rig(&dir, "echo ran; exit 0");
        rig.open_prompt();
        rig.type_text("/loop every 1s: run the tests");
        rig.press(KeyCode::Enter);
        rig.wait("the first run", |app| app.loop_runs("L1") >= 1 && !app.loop_running("L1"));
        rig.open_prompt();
        rig.type_text("/loop stop l1");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "L1 stopped after 1 run");
        assert!(loops_panel(&mut rig).contains("No loops"), "gone from the list");
        rig.open_prompt();
        rig.type_text("/loop stop L9");
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("no loop called L9"), "{}", rig.status());
    }

    #[test]
    fn a_failed_run_is_reported_and_the_loop_carries_on() {
        let dir = crate::workspace::testdir::TestDir::new("loop");
        // a warning on stderr must not hide what the run itself said
        let mut rig = loop_rig(&dir, "echo 'tests failed: 2'; echo 'warning: noise' >&2; exit 3");
        rig.open_prompt();
        rig.type_text("/loop every 1s: run the tests");
        rig.press(KeyCode::Enter);
        rig.wait("the failure notice", |app| app.view().status.contains("L1 failed in claude (exit 3)"));
        let text = loops_panel(&mut rig);
        assert!(text.contains("failed (exit 3)") && text.contains("tests failed: 2"), "{text}");
        rig.wait("the next run all the same", |app| app.loop_runs("L1") >= 2);
    }

    #[test]
    fn a_limit_met_by_a_loop_takes_the_agent_out() {
        let dir = crate::workspace::testdir::TestDir::new("loop");
        let mut rig = loop_rig(&dir, "echo \"You've hit your session limit · resets 3:45pm\"; exit 1");
        rig.open_prompt();
        rig.type_text("/loop every 1s: run the tests");
        rig.press(KeyCode::Enter);
        rig.wait("claude to be marked", |app| app.view().tabs[0].health == Health::Cooling);
        // with its only agent out, the loop waits instead of hammering it
        let runs = rig.app.loop_runs("L1");
        rig.settle();
        rig.settle();
        rig.settle();
        assert_eq!(rig.app.loop_runs("L1"), runs, "no run while every choice is out");
        assert!(loops_panel(&mut rig).contains("waiting"), "and the panel says why");
    }

    #[test]
    fn loops_cannot_be_set_to_run_more_often_than_once_a_minute() {
        let dir = crate::workspace::testdir::TestDir::new("loop");
        let mut rig = Rig::new(vec![headless_claude(dir.path(), "exit 0")]);
        rig.open_prompt();
        rig.type_text("/loop every 5s: run the tests");
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("at least 1m apart"), "{}", rig.status());
        assert_eq!(rig.app.loop_runs("L1"), 0);
    }

    #[test]
    fn the_app_asks_to_be_woken_for_the_next_loop_run() {
        let dir = crate::workspace::testdir::TestDir::new("loop");
        let mut rig = loop_rig(&dir, "exit 0");
        rig.open_prompt();
        rig.type_text("/loop every 1s: run the tests");
        rig.press(KeyCode::Enter);
        rig.wait("the first run", |app| app.loop_runs("L1") >= 1 && !app.loop_running("L1"));
        rig.app.tick(Instant::now());
        let wake = rig.app.next_deadline().expect("a loop needs a wake-up");
        assert!(wake <= Instant::now() + Duration::from_secs(1));
    }

    #[test]
    fn the_agent_gets_the_space_left_by_the_bars_and_follows_resizes() {
        let mut rig = Rig::new(vec![bash("size", "stty size; read go; stty size; cat")]);
        rig.wait("first size", |app| app.screen_text(0).contains("21 80"));
        rig.app.handle(AppEvent::Term(Event::Resize(100, 30)));
        rig.press(KeyCode::Enter);
        rig.wait("second size", |app| app.screen_text(0).contains("27 100"));
    }

    #[test]
    fn a_program_that_asks_where_the_cursor_is_gets_an_answer() {
        let script =
            r"stty raw -echo; printf 'ab\033[6n'; IFS= read -r -d R pos; stty sane; echo; echo answer:${pos#*[}; cat";
        let mut rig = Rig::new(vec![bash("ask", script)]);
        rig.wait("the answer", |app| app.screen_text(0).contains("answer:1;3"));
    }

    #[test]
    fn the_wheel_scrolls_history_and_a_key_returns_to_the_live_screen() {
        let mut rig = Rig::new(vec![bash("long", "seq 1 200; cat")]);
        rig.wait("output", |app| app.screen_text(0).contains("200"));
        rig.mouse(MouseEventKind::ScrollUp, 5, 5);
        assert_eq!(rig.app.scrollback_offset(0), 3);
        assert!(rig.status().contains("3 lines back"), "{}", rig.status());
        rig.mouse(MouseEventKind::ScrollDown, 5, 5);
        assert_eq!(rig.app.scrollback_offset(0), 0);
        rig.mouse(MouseEventKind::ScrollUp, 5, 5);
        rig.press(KeyCode::Char('x'));
        assert_eq!(rig.app.scrollback_offset(0), 0);
    }

    #[test]
    fn shift_page_keys_scroll_half_a_screen() {
        let mut rig = Rig::new(vec![bash("long", "seq 1 200; cat")]);
        rig.wait("output", |app| app.screen_text(0).contains("200"));
        rig.key(KeyCode::PageUp, KeyModifiers::SHIFT);
        assert_eq!(rig.app.scrollback_offset(0), 10);
        rig.key(KeyCode::PageDown, KeyModifiers::SHIFT);
        assert_eq!(rig.app.scrollback_offset(0), 0);
    }

    #[test]
    fn full_screen_programs_get_page_keys_instead_of_alb_history() {
        // Claude Code runs full screen and scrolls its own transcript with
        // PgUp and PgDn. alb keeps no history for such a screen.
        let mut rig = Rig::new(vec![bash("full", r"printf '\033[?1049h'; echo ready; cat -v")]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        rig.key(KeyCode::PageUp, KeyModifiers::SHIFT);
        rig.wait("page up", |app| app.screen_text(0).contains("^[[5~"));
        rig.key(KeyCode::PageDown, KeyModifiers::SHIFT);
        rig.wait("page down", |app| app.screen_text(0).contains("^[[6~"));
        assert!(!rig.app.screen_text(0).contains("^[[A"), "arrow keys would walk through input history");
        assert_eq!(rig.app.scrollback_offset(0), 0);
    }

    #[test]
    fn the_wheel_sends_arrow_keys_to_a_full_screen_program_without_mouse_support() {
        // What terminals do for programs like less.
        let mut rig = Rig::new(vec![bash("full", r"printf '\033[?1049h'; echo ready; cat -v")]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        rig.mouse(MouseEventKind::ScrollUp, 5, 5);
        rig.wait("arrows", |app| app.screen_text(0).contains("^[[A^[[A^[[A"));
    }

    #[test]
    fn mouse_events_go_to_a_program_that_asked_for_them() {
        let mut rig = Rig::new(vec![bash("mousey", r"printf '\033[?1000h\033[?1006h'; echo ready; cat -v")]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        // the pane starts on terminal row 1, so row 2 is the pane's second row
        rig.mouse(MouseEventKind::Down(MouseButton::Left), 2, 2);
        rig.wait("the click", |app| app.screen_text(0).contains("[<0;3;2M"));
    }

    #[test]
    fn dragging_selects_text_and_copies_it() {
        let mut rig = Rig::new(vec![bash("text", "echo 'copy this text'; cat")]);
        rig.wait("text", |app| app.screen_text(0).contains("copy this text"));
        rig.mouse(MouseEventKind::Down(MouseButton::Left), 0, 1);
        rig.mouse(MouseEventKind::Drag(MouseButton::Left), 8, 1);
        assert!(rig.app.view().selection.is_some());
        assert_eq!(rig.app.take_copied(), None, "nothing is copied before the button is released");
        rig.mouse(MouseEventKind::Up(MouseButton::Left), 8, 1);
        assert_eq!(rig.app.take_copied().as_deref(), Some("copy this"));
        assert_eq!(rig.app.take_copied(), None);
        let osc52 = format!("\x1b]52;c;{}\x07", crate::host::base64(b"copy this"));
        assert!(String::from_utf8_lossy(&rig.app.take_host_output()).contains(&osc52));
        rig.press(KeyCode::Char('x'));
        assert!(rig.app.view().selection.is_none(), "typing clears the selection");
    }

    #[test]
    fn a_plain_click_selects_nothing() {
        let mut rig = Rig::echoing();
        rig.mouse(MouseEventKind::Down(MouseButton::Left), 3, 1);
        rig.mouse(MouseEventKind::Up(MouseButton::Left), 3, 1);
        assert!(rig.app.view().selection.is_none());
        assert_eq!(rig.app.take_copied(), None);
    }

    #[test]
    fn paste_is_bracketed_for_a_program_that_asked_for_that() {
        let mut rig = Rig::new(vec![bash("paste", r"printf '\033[?2004h'; echo ready; cat -v")]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        rig.app.handle(AppEvent::Term(Event::Paste("pasted words".into())));
        rig.wait("the paste", |app| app.screen_text(0).contains("[200~pasted words"));
    }

    #[test]
    fn paste_into_the_prompt_bar_stays_in_the_prompt_bar() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.app.handle(AppEvent::Term(Event::Paste("two\nlines".into())));
        assert_eq!(rig.app.prompt_text(), "two\nlines");
    }

    #[test]
    fn ctrl_z_does_not_leave_an_agent_frozen() {
        // Stands in for a CLI that suspends itself on ctrl+z and expects a
        // shell's "fg" to bring it back.
        let script = "stty raw -echo; echo ready; dd bs=1 count=1 2>/dev/null >/dev/null; kill -STOP $$; stty sane; echo resumed; cat";
        let mut rig = Rig::new(vec![bash("suspender", script)]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        rig.key(KeyCode::Char('z'), CTRL);
        rig.wait("resume", |app| app.screen_text(0).contains("resumed"));
    }

    #[test]
    fn terminal_focus_changes_are_passed_to_a_program_that_asked() {
        let mut rig = Rig::new(vec![bash("focus", r"printf '\033[?1004h'; echo ready; cat -v")]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        rig.app.handle(AppEvent::Term(Event::FocusLost));
        rig.wait("focus report", |app| app.screen_text(0).contains("^[[O"));
    }

    #[test]
    fn status_line_names_the_agent_and_says_why_it_is_the_one_on_screen() {
        let rig = Rig::echoing();
        let status = rig.status();
        assert!(status.contains("one"), "{status}");
        assert!(status.contains("your pick"), "{status}");
    }

    #[test]
    fn mouse_command_turns_mouse_capture_off_and_on() {
        let mut rig = Rig::echoing();
        assert!(rig.app.mouse_enabled());
        rig.open_prompt();
        rig.type_text("/mouse off");
        rig.press(KeyCode::Enter);
        assert!(!rig.app.mouse_enabled());
        rig.open_prompt();
        rig.type_text("/mouse");
        rig.press(KeyCode::Enter);
        assert!(rig.app.mouse_enabled());
    }

    #[test]
    fn output_from_a_replaced_process_is_ignored() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/restart");
        rig.press(KeyCode::Enter);
        // an event from the process that was just replaced
        rig.app.handle(AppEvent::Pane { tab: 0, generation: 1, event: PaneEvent::Output(b"stale-output".to_vec()) });
        rig.wait("new process", |app| app.screen_text(0).contains("one-ready"));
        assert!(!rig.app.screen_text(0).contains("stale-output"));
    }

    // ---- typing through alb (auto) ---------------------------------------

    /// A fake codex: its composer mark, then it echoes what it gets.
    const CODEX_BOX: &str = "echo \"args: $*\"; printf '%s\\n' '› Ask Codex to do anything'; cat";

    /// Shows its input box, then after the first line a question with no
    /// input box, then the box again.
    const ASKS_AFTER_FIRST_LINE: &str = "printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; read first; printf '\\033[2J\\033[H'; printf '%s\\n' ' Allow this command?' ' ❯ 1. Yes' '   2. No'; read -n1 answer; printf '\\033[2J\\033[H'; echo \"ANSWERED:$answer\"; printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; cat";

    /// Shows its input box, and at the first key that reaches it a question
    /// in the place of the box. Says so if a line is ever entered there.
    const ASKS_AS_SOON_AS_TYPED_TO: &str = "printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; IFS= read -r -n1 first; printf '\\033[2J\\033[H'; printf '%s\\n' ' Update available' ' ❯ 1. Update now' '   2. Skip'; IFS= read -r rest; echo ENTER-WAS-PRESSED; cat";

    #[test]
    fn enter_is_not_pressed_when_a_question_opens_over_the_box_alb_typed_into() {
        // seen 2026-12-04: codex opened its "Update available" question
        // while alb was typing a message for it. alb's Enter chose "Update
        // now", codex was upgraded through Homebrew and the message was lost.
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, ASKS_AS_SOON_AS_TYPED_TO);
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        rig.wait("the question", |app| app.screen_text(0).contains("Update available"));
        rig.wait("the message to come back", |app| app.prompt_text() == "add rate limiting");
        assert_eq!(
            rig.status(),
            "claude opened something over its input box · nothing was sent · your message is back in the bar"
        );
        rig.rest(Duration::from_millis(600));
        assert!(!rig.app.screen_text(0).contains("ENTER-WAS-PRESSED"), "{}", rig.app.screen_text(0));
    }

    fn auto_claude(dir: &crate::workspace::testdir::TestDir, body: &str) -> Rig {
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", body)], None);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig
    }

    #[test]
    fn typing_lands_in_the_alb_bar_without_a_key_to_open_it() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, CLAUDE_BOX);
        assert_eq!(rig.app.focus(), Focus::Prompt);
        assert!(rig.app.view().placeholder.contains("alb picks"), "{}", rig.app.view().placeholder);

        rig.type_text("add rate limiting");
        assert_eq!(rig.app.prompt_text(), "add rate limiting");
        assert!(!rig.app.screen_text(0).contains("add rate limiting"), "nothing reached the agent yet");

        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → claude·sonnet (first choice for build work · started on sonnet)");
        rig.wait("the task", |app| app.screen_text(0).matches("add rate limiting").count() == 2);
        assert_eq!(rig.app.focus(), Focus::Prompt, "the next message is typed in the same place");
        assert_eq!(rig.app.prompt_text(), "");
    }

    #[test]
    fn keys_that_are_not_text_go_to_the_agent() {
        // interrupting with Esc, shift+tab and the arrows must work as they
        // do in the CLI itself
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, CLAUDE_BOX);
        rig.press(KeyCode::Esc);
        rig.wait("the Esc", |app| app.screen_text(0).contains("^["));
        rig.press(KeyCode::BackTab);
        rig.wait("shift+tab", |app| app.screen_text(0).contains("^[[Z"));
        rig.press(KeyCode::Down);
        rig.wait("the arrow", |app| app.screen_text(0).contains("^[[B"));
        rig.press(KeyCode::Left);
        rig.wait("the arrow", |app| app.screen_text(0).contains("^[[D"));
        assert_eq!(rig.app.focus(), Focus::Prompt);
        assert_eq!(rig.app.prompt_text(), "");
    }

    #[test]
    fn a_draft_in_the_bar_is_edited_there_and_survives_an_escape() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, CLAUDE_BOX);
        rig.type_text("abcd");
        rig.press(KeyCode::Backspace);
        rig.press(KeyCode::Left);
        rig.press(KeyCode::Char('X'));
        assert_eq!(rig.app.prompt_text(), "abXc");
        rig.press(KeyCode::Esc);
        rig.wait("the Esc", |app| app.screen_text(0).contains("^["));
        assert_eq!(rig.app.prompt_text(), "abXc", "Esc interrupts the agent; the draft is kept");
        rig.press(KeyCode::End);
        rig.key(KeyCode::Enter, KeyModifiers::SHIFT);
        rig.type_text("more");
        assert_eq!(rig.app.prompt_text(), "abXc\nmore", "shift+enter starts a new line, as in the CLIs");
    }

    #[test]
    fn enter_with_nothing_typed_goes_to_the_agent() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let body = "printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; read line; echo GOT-ENTER; cat";
        let mut rig = auto_claude(&dir, body);
        rig.press(KeyCode::Enter);
        rig.wait("the Enter", |app| app.screen_text(0).contains("GOT-ENTER"));
    }

    #[test]
    fn a_question_from_the_agent_gets_the_keys_until_it_is_answered() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, ASKS_AFTER_FIRST_LINE);
        assert!(rig.app.view().prompt_focused);
        rig.type_text("go");
        rig.press(KeyCode::Enter);
        rig.wait("the question", |app| app.screen_text(0).contains("Allow this command?"));
        rig.wait("alb to see it is a question", |app| !app.view().prompt_focused);
        assert!(rig.app.view().placeholder.contains("claude is asking"), "{}", rig.app.view().placeholder);

        rig.press(KeyCode::Char('1'));
        rig.wait("the answer", |app| app.screen_text(0).contains("ANSWERED:1"));
        assert_eq!(rig.app.prompt_text(), "", "the answer was not taken for a new message");
        rig.wait("the input box", |app| app.view().prompt_focused);
        rig.type_text("next");
        assert_eq!(rig.app.prompt_text(), "next");
    }

    #[test]
    fn a_draft_already_begun_is_not_split_by_a_question() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, ASKS_AFTER_FIRST_LINE);
        rig.type_text("go");
        rig.press(KeyCode::Enter);
        rig.type_text("while");
        rig.wait("alb to see the question", |app| app.screen_text(0).contains("Allow this command?"));
        rig.settle();
        rig.type_text(" waiting");
        assert_eq!(rig.app.prompt_text(), "while waiting");
        assert!(!rig.app.screen_text(0).contains("ANSWERED"));
    }

    #[test]
    fn the_app_asks_to_be_woken_when_a_question_has_stood_long_enough() {
        // the real main loop sleeps until `next_deadline`
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, ASKS_AFTER_FIRST_LINE);
        assert!(rig.app.view().prompt_focused);
        rig.type_text("go");
        rig.press(KeyCode::Enter);
        let give_up = Instant::now() + Duration::from_secs(5);
        while rig.app.view().prompt_focused {
            assert!(Instant::now() < give_up, "never woken to notice the question");
            let wait = rig
                .app
                .next_deadline()
                .map_or(Duration::from_secs(10), |at| at.saturating_duration_since(Instant::now()));
            if let Ok(event) = rig.rx.recv_timeout(wait) {
                rig.app.handle(event);
            }
            rig.app.tick(Instant::now());
        }
    }

    #[test]
    fn text_typed_before_the_agent_is_up_goes_to_the_bar() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let slow = format!("sleep 0.4; echo starting; sleep 0.1; {CLAUDE_BOX}");
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", &slow)], None);
        rig.type_text("fix ");
        rig.wait("the first output", |app| app.screen_text(0).contains("starting"));
        rig.type_text("it");
        assert_eq!(rig.app.prompt_text(), "fix it");
    }

    #[test]
    fn a_question_at_start_up_gets_the_keys_once_the_screen_stands_still() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let question = "printf '%s\\n' ' Do you trust this folder?' ' ❯ 1. Yes' '   2. No'; read -n1 answer; echo \"ANSWERED:$answer\"; cat";
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", question)], None);
        rig.wait("the question", |app| app.screen_text(0).contains("trust this folder"));
        rig.wait("alb to see it is a question", |app| !app.view().prompt_focused);
        rig.press(KeyCode::Char('1'));
        rig.wait("the answer", |app| app.screen_text(0).contains("ANSWERED:1"));
        assert_eq!(rig.app.prompt_text(), "");
    }

    #[test]
    fn ctrl_backslash_types_one_message_straight_to_the_agent() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, CLAUDE_BOX);
        rig.open_prompt();
        assert_eq!(rig.app.focus(), Focus::Agent);
        assert!(rig.app.view().placeholder.contains("straight to claude"), "{}", rig.app.view().placeholder);
        rig.type_text("/resume");
        rig.wait("the text", |app| app.screen_text(0).contains("/resume"));
        assert_eq!(rig.app.prompt_text(), "");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.focus(), Focus::Prompt, "after one message typing goes through alb again");
    }

    #[test]
    fn pasted_text_goes_where_typed_text_would() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, ASKS_AFTER_FIRST_LINE);
        rig.app.handle(AppEvent::Term(Event::Paste("go".into())));
        assert_eq!(rig.app.prompt_text(), "go");
        rig.press(KeyCode::Enter);
        rig.wait("alb to see the question", |app| !app.view().prompt_focused);
        rig.app.handle(AppEvent::Term(Event::Paste("2".into())));
        rig.wait("the answer", |app| app.screen_text(0).contains("ANSWERED:2"));
    }

    #[test]
    fn a_tab_alb_cannot_read_keeps_typing_for_itself() {
        // a program alb has no pattern for might be asking anything
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig =
            Rig::auto(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX), bash("shell", "echo shell-ready; cat")], None);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(rig.app.focus(), Focus::Agent);
        rig.wait("the shell", |app| app.screen_text(1).contains("shell-ready"));
        rig.type_text("ls");
        rig.wait("the text", |app| app.screen_text(1).contains("ls"));
        rig.key(KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(rig.app.focus(), Focus::Prompt);
    }

    fn claude_and_codex(dir: &crate::workspace::testdir::TestDir) -> Rig {
        let agents = vec![fake_cli(dir.path(), "claude", CLAUDE_BOX), fake_cli(dir.path(), "codex", CODEX_BOX)];
        let mut rig = Rig::auto(agents, None);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig
    }

    /// Types a message into the bar and waits for it to reach `tab`.
    fn say(rig: &mut Rig, text: &str, tab: usize) {
        rig.type_text(text);
        rig.press(KeyCode::Enter);
        let needle = text.trim_start_matches(|c: char| c == '@' || c.is_alphanumeric()).trim().to_string();
        // once as typed, once as the stand-in agent repeats the line it got
        rig.wait("the message to be sent", move |app| app.screen_text(tab).matches(&needle).count() >= 2);
        rig.settle();
    }

    #[test]
    fn a_follow_up_stays_with_the_agent_that_holds_the_conversation() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "@codex add rate limiting", 1);
        assert_eq!(rig.app.active(), 1);

        // claude is the first choice for build work, but the talk is with codex
        say(&mut rig, "now cover it with tests", 1);
        assert_eq!(rig.app.active(), 1);
        assert_eq!(rig.status(), "› build → codex (same conversation)");
        assert!(!rig.app.screen_text(1).contains("another coding agent"), "{}", rig.app.screen_text(1));
    }

    #[test]
    fn a_follow_up_stays_with_its_agent_when_that_agents_quota_runs_low() {
        // seen 2026-12-04: with claude above 75% used every message left
        // it, and had to be sent back by hand each time
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "add rate limiting", 0);
        rig.signal(Signal::Usage {
            agent: "claude".into(),
            windows: vec![Window { minutes: 10080, used_percent: 90.0, resets_at: epoch_now() + 5 * 24 * 3600 }],
        });

        say(&mut rig, "now cover it with tests", 0);
        assert_eq!(rig.app.active(), 0);
        assert_eq!(rig.status(), "› build → claude·sonnet (same conversation)");
        assert!(!rig.app.screen_text(1).contains("cover it with tests"));
    }

    #[test]
    fn a_message_sent_back_to_an_agent_low_on_quota_stays_there_afterwards() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        rig.signal(Signal::Usage {
            agent: "claude".into(),
            windows: vec![Window { minutes: 10080, used_percent: 90.0, resets_at: epoch_now() + 5 * 24 * 3600 }],
        });
        // a new task goes to codex, because claude is far behind
        say(&mut rig, "add rate limiting", 1);
        assert!(rig.status().starts_with("› build → codex (claude is 90% used with"), "{}", rig.status());
        // the user wants claude for it, and says so once
        say(&mut rig, "@claude take this over", 0);
        say(&mut rig, "now cover it with tests", 0);
        assert_eq!(rig.status(), "› build → claude·sonnet (same conversation)");
        assert_eq!(rig.app.active(), 0);
    }

    #[test]
    fn a_message_that_changes_agent_takes_the_conversation_along() {
        // seen 2026-12-04: the next agent was told to go and read a file
        // and the git diff "if the request depends on it". It spent half a
        // minute and a 3,700-line diff on a one-line change, and when the
        // talk had been with agy it found nothing at all.
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let agents = vec![fake_cli(dir.path(), "claude", CLAUDE_BOX), fake_cli(dir.path(), "codex", CODEX_BOX)];
        let mut rig = Rig::auto(agents, Some(Box::new(Briefing)));
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        say(&mut rig, "add rate limiting", 0);
        say(&mut rig, "@codex now cover it with tests", 1);
        let screen = rig.app.screen_text(1);
        assert!(screen.contains("another coding agent (claude). You have not seen this part of it"), "{screen}");
        assert!(screen.contains("one replied: Limiter added, codex."), "{screen}");
        assert!(screen.contains("The whole record is in /p/.alb/transcript.md.)"), "{screen}");
        assert!(!screen.contains("git diff") && !screen.contains("state.md"), "no errand first:\n{screen}");
    }

    #[test]
    fn a_line_for_the_shell_is_sent_as_typed_and_never_with_a_note() {
        // A CLI in shell mode runs what it is given. A note from alb after
        // the command would be run too, and a brief quotes replies that are
        // full of backticks.
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let agents = vec![fake_cli(dir.path(), "claude", CLAUDE_BOX), fake_cli(dir.path(), "codex", CODEX_BOX)];
        let mut rig = Rig::auto(agents, Some(Box::new(Briefing)));
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        say(&mut rig, "add rate limiting", 0);
        // to the agent on screen: no routing by its wording, no restart
        rig.type_text("!grep -rn plan src");
        assert_eq!(rig.status(), "↵ claude runs this in its shell mode · sent as typed");
        rig.press(KeyCode::Enter);
        rig.wait("the line", |app| app.screen_text(0).contains("!grep -rn plan src"));
        assert_eq!(rig.app.active(), 0);
        assert!(rig.app.plan.is_none(), "the word plan in a command asks for no plan");
        // to an agent that is named: shown, and given the line alone
        rig.type_text("@codex !ls -la");
        assert_eq!(rig.status(), "↵ codex runs this in its shell mode · sent as typed");
        rig.press(KeyCode::Enter);
        rig.wait("the line", |app| app.screen_text(1).contains("!ls -la"));
        assert_eq!(rig.app.active(), 1);
        rig.rest(Duration::from_millis(400));
        let screen = rig.app.screen_text(1);
        assert!(!screen.contains("alb:") && !screen.contains("replied"), "nothing but the line:\n{screen}");
    }

    #[test]
    fn the_mark_that_opens_a_shell_line_is_typed_and_the_command_pasted() {
        // seen 2026-12-04: agy took a pasted "!pwd" for a message and asked
        // its model. Typed, the "!" opens shell mode in all three CLIs.
        let mut rig = Rig::new(vec![bash("paste", r"printf '\033[?2004h'; echo ready; cat -v")]);
        rig.wait("ready", |app| app.screen_text(0).contains("ready"));
        rig.open_prompt();
        rig.type_text("!ls -la");
        rig.press(KeyCode::Enter);
        rig.wait("the line", |app| app.screen_text(0).contains("!^[[200~ls -la^[[201~"));
    }

    /// A codex whose box is drawn under a rule, as 0.174 draws it.
    fn boxed_codex(dir: &crate::workspace::testdir::TestDir, then: &str) -> Rig {
        let body = format!("rule='──────────────────────────────'; printf '%s\\n› ' \"$rule\"; {then}");
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "codex", &body)], None);
        rig.wait("codex", |app| app.screen_text(0).contains("›"));
        rig
    }

    #[test]
    fn an_enter_the_cli_did_not_take_is_pressed_again() {
        // seen 2026-12-04: codex 0.174.0 had only just started when alb
        // pasted a line and pressed Enter. codex dropped the key. The line
        // stayed in its box, unsent, and alb said it had been sent.
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let deaf_once = "IFS= read -r first; printf '%s\\n› %s' \"$rule\" \"$first\"; IFS= read -r again; \
                         printf 'sent: %s\\n%s\\n› ' \"$first\" \"$rule\"; cat";
        let mut rig = boxed_codex(&dir, deaf_once);
        rig.type_text("fix the flaky test");
        rig.press(KeyCode::Enter);
        rig.wait("the message to be sent", |app| app.screen_text(0).contains("sent: fix the flaky test"));
        rig.rest(Duration::from_millis(700));
        assert!(!rig.app.screen_text(0).contains("sent: \n"), "{}", rig.app.screen_text(0));
        assert!(!rig.status().contains("has not taken"), "{}", rig.status());
    }

    #[test]
    fn an_enter_that_was_taken_is_not_pressed_again() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let counting = "n=0; while IFS= read -r line; do n=$((n+1)); \
                        printf 'line %s: [%s]\\n%s\\n› ' \"$n\" \"$line\" \"$rule\"; done";
        let mut rig = boxed_codex(&dir, counting);
        rig.type_text("fix the flaky test");
        rig.press(KeyCode::Enter);
        rig.wait("the message to be sent", |app| app.screen_text(0).contains("line 1: [fix the flaky test]"));
        rig.rest(Duration::from_millis(900));
        assert!(!rig.app.screen_text(0).contains("line 2:"), "{}", rig.app.screen_text(0));
    }

    #[test]
    fn the_bar_stops_saying_a_message_is_on_its_way_once_enter_is_pressed() {
        // seen 2026-12-04: "waiting for its input box" stood in the bar
        // while alb was only looking at the box again after Enter
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let counting = "n=0; while IFS= read -r line; do n=$((n+1)); \
                        printf 'line %s: [%s]\\n%s\\n› ' \"$n\" \"$line\" \"$rule\"; done";
        let mut rig = boxed_codex(&dir, counting);
        rig.app.set_timing(Timing { enter_again: Duration::from_secs(3), ..quick() });
        rig.type_text("fix the flaky test");
        rig.press(KeyCode::Enter);
        rig.wait("the message to be sent", |app| app.screen_text(0).contains("line 1: [fix the flaky test]"));
        assert_eq!(rig.app.view().placeholder, "type a message · alb picks the agent and model");
    }

    #[test]
    fn a_message_the_cli_never_takes_stays_in_its_box_and_alb_says_so() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let deaf = "while IFS= read -r line; do [ -n \"$line\" ] && kept=\"$line\"; \
                    printf '%s\\n› %s' \"$rule\" \"$kept\"; done";
        let mut rig = boxed_codex(&dir, deaf);
        rig.type_text("fix the flaky test");
        rig.press(KeyCode::Enter);
        rig.wait("alb to stop pressing", |app| app.view().status.contains("has not taken"));
        assert_eq!(
            rig.status(),
            "codex has not taken your message · it is still in its box · press Enter there to send it"
        );
        // Enter was pressed four times in all, and the message is not also
        // put back in the bar: it would be sent twice.
        assert_eq!(rig.app.screen_text(0).matches("› fix the flaky test").count(), 5, "{}", rig.app.screen_text(0));
        assert_eq!(rig.app.prompt_text(), "");
        rig.rest(Duration::from_millis(700));
        assert_eq!(rig.app.screen_text(0).matches("› fix the flaky test").count(), 5, "and no more after that");
    }

    #[test]
    fn a_limit_met_by_a_command_of_the_cli_hands_nothing_over() {
        // seen 2026-12-04: a shell line met agy's limit, and alb handed "the
        // last request" to another agent, with a snapshot and a restart
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/compact");
        rig.press(KeyCode::Enter);
        rig.wait("the command", |app| app.screen_text(0).matches("/compact").count() == 2);
        rig.limit("one");
        assert!(rig.app.handoff.is_none(), "{}", rig.status());
        assert_eq!(rig.status(), "⚠ one hit its limit · that was a command of its own, so nothing was handed over");
    }

    #[test]
    fn a_limit_on_the_model_agy_chose_itself_takes_out_that_family_alone() {
        // seen 2026-12-04: agy runs the model it was last set to when
        // nobody names one. A refusal there said nothing of its other
        // models, and alb took all of agy out for three days.
        let dir = crate::workspace::testdir::TestDir::new("agy");
        let body = "printf '%s\\n' '──────────────────────────────' '> ' '──────────────────────────────' \
                    '? for shortcuts        auto · Gemini 4 Neon · high'\ncat";
        let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), fake_cli(dir.path(), "agy", body)]);
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        rig.wait("agy", |app| app.screen_text(1).contains("Gemini 4 Neon"));
        // what agy's own usage command told alb at the start
        let window = Window { minutes: 10_080, used_percent: 100.0, resets_at: epoch_now() + 3600 };
        rig.signal(Signal::Usage { agent: "agy:gemini".into(), windows: vec![window] });
        rig.limit("agy");
        let now = epoch_now();
        assert_eq!(rig.app.quotas.health("agy:gemini", now), Health::Cooling);
        assert_eq!(rig.app.quotas.health("agy", now), Health::Ok, "its other models are not held back");
    }

    #[test]
    fn a_family_is_read_off_agys_screen_only_when_agy_itself_reported_figures_for_it() {
        // The last line of a question has the same shape as the line that
        // names the model. A word from it must not become a family.
        let dir = crate::workspace::testdir::TestDir::new("agy");
        let body = "printf '%s\\n' 'Switch to another model?' '> Yes' '  No' \
                    'up and down to move · enter to choose · esc to cancel'\ncat";
        let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), fake_cli(dir.path(), "agy", body)]);
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        rig.wait("agy", |app| app.screen_text(1).contains("esc to cancel"));
        let window = Window { minutes: 10_080, used_percent: 100.0, resets_at: epoch_now() + 3600 };
        rig.signal(Signal::Usage { agent: "agy:gemini".into(), windows: vec![window] });
        rig.limit("agy");
        assert_eq!(rig.app.quotas.families("agy"), ["gemini"], "nothing was filed under a word of the question");
        assert_eq!(rig.app.quotas.health("agy", epoch_now()), Health::Cooling, "held against agy, as before");
    }

    #[test]
    fn a_refusal_held_against_all_of_agy_spares_a_family_whose_own_figures_show_room() {
        // A refusal on a model alb could not name is filed under the agent.
        // It says nothing of a family that reports quota left.
        let dir = crate::workspace::testdir::TestDir::new("agy");
        let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), fake_cli(dir.path(), "agy", "cat")]);
        let window = Window { minutes: 300, used_percent: 7.0, resets_at: epoch_now() + 3600 };
        rig.signal(Signal::Usage { agent: "agy:claude".into(), windows: vec![window] });
        rig.limit("agy");
        assert_eq!(rig.app.quotas.health("agy", epoch_now()), Health::Cooling);
        let choice = |text: &str| Candidate::parse(text).unwrap();
        assert_eq!(rig.app.unavailable(&choice("agy:claude-sonnet-5-5-medium")), None);
        let other = rig.app.unavailable(&choice("agy:gemini-neon-high"));
        assert!(other.is_some_and(|why| why.starts_with("is out of quota")), "nothing shows room there");
    }

    #[test]
    fn a_follow_up_moves_to_another_agent_with_a_note_when_its_agent_cannot_run() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "add rate limiting", 0);
        rig.signal(Signal::Usage {
            agent: "claude".into(),
            windows: vec![Window { minutes: 300, used_percent: 100.0, resets_at: epoch_now() + 3600 }],
        });

        say(&mut rig, "now cover it with tests", 1);
        assert_eq!(rig.app.active(), 1);
        assert!(rig.status().starts_with("› build → codex (claude is out of quota for another"), "{}", rig.status());
        let screen = rig.app.screen_text(1);
        assert!(screen.contains("another coding agent (claude)"), "{screen}");
        assert!(!rig.app.screen_text(0).contains("cover it with tests"));
    }

    #[test]
    fn real_work_after_a_quick_question_moves_the_conversation_to_a_bigger_model() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let (watch, seen) = watched();
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        say(&mut rig, "fix the typo in the readme", 0);
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → claude·sonnet (same conversation · now on sonnet)");
        rig.wait("the restart", |app| app.screen_text(0).contains("args: --model sonnet --resume abc"));
        assert_eq!(*seen.lock().unwrap(), ["claude", "claude", "claude resumes abc"]);
    }

    #[test]
    fn a_quick_question_in_a_conversation_does_not_restart_the_agent() {
        // seen 2026-12-04: "what does it print?" restarted claude on its
        // small model, and the next message restarted it again
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let (watch, seen) = watched();
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        say(&mut rig, "add rate limiting", 0);
        say(&mut rig, "fix the typo in the readme", 0);
        assert_eq!(rig.status(), "› routine → claude·sonnet (same conversation)");
        assert_eq!(*seen.lock().unwrap(), ["claude", "claude"], "no restart for one small question");
    }

    #[test]
    fn the_first_message_to_a_fresh_agent_carries_no_note() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "@codex add rate limiting", 1);
        assert!(!rig.app.screen_text(1).contains("another coding agent"), "{}", rig.app.screen_text(1));
    }

    #[test]
    fn after_a_long_silence_the_work_stays_where_it_was_when_nothing_is_gained_by_moving() {
        // seen 2026-12-04: back from a break, the next message went to
        // another agent, which knew nothing of the conversation
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        rig.app.set_timing(Timing { conversation_idle: Duration::from_millis(700), ..quick() });
        say(&mut rig, "@codex add rate limiting", 1);

        rig.rest(Duration::from_millis(800));
        say(&mut rig, "write the release notes", 1);
        assert_eq!(rig.app.active(), 1);
        assert_eq!(rig.status(), "› build → codex (same conversation)");
    }

    #[test]
    fn after_a_long_silence_the_next_task_leaves_an_agent_that_is_far_behind() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        rig.app.set_timing(Timing { conversation_idle: Duration::from_millis(700), ..quick() });
        say(&mut rig, "@codex add rate limiting", 1);
        rig.signal(Signal::Usage {
            agent: "codex".into(),
            windows: vec![Window { minutes: 10080, used_percent: 87.0, resets_at: epoch_now() + 5 * 24 * 3600 + 30 }],
        });

        // nobody says anything for a while: the next message may be a new
        // task, and codex is being used up far faster than its week allows
        rig.rest(Duration::from_millis(800));
        say(&mut rig, "write the release notes", 0);
        assert_eq!(rig.app.active(), 0);
        assert_eq!(rig.status(), "› build → claude·sonnet (codex is 87% used with 5d to go · started on sonnet)");
        // the earlier talk was with codex, and claude is told about it
        let screen = rig.app.screen_text(0);
        assert!(screen.contains("another coding agent (codex)"), "{screen}");
    }

    /// A stand-in codex that takes four seconds over every message, drawing
    /// all the while as a CLI with a spinner does.
    const SLOW_CODEX: &str = "printf '%s\n' '› Ask Codex to do anything'; while read line; do echo \"got:$line\"; for i in $(seq 1 40); do printf '.'; sleep 0.1; done; printf '\n%s\n' '› Ask Codex to do anything'; done";

    #[test]
    fn an_agent_still_at_work_holds_its_conversation_however_long_it_takes() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let agents = vec![fake_cli(dir.path(), "claude", CLAUDE_BOX), fake_cli(dir.path(), "codex", SLOW_CODEX)];
        let mut rig = Rig::auto(agents, None);
        rig.app.set_timing(Timing { conversation_idle: Duration::from_millis(700), ..quick() });
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.type_text("@codex add rate limiting");
        rig.press(KeyCode::Enter);
        rig.wait("codex to get the task", |app| app.screen_text(1).contains("got:add rate limiting"));

        // the last word was said longer ago than a conversation may rest,
        // but codex has been busy with it ever since
        rig.rest(Duration::from_millis(1200));
        rig.type_text("now cover it with tests");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → codex (same conversation)");
    }

    // ---- what Enter will do, said before it is pressed -----------------------

    #[test]
    fn the_status_line_says_where_a_message_will_go_while_it_is_typed() {
        // seen 2026-12-04: the choice showed only after Enter, when the
        // message was already on its way to an agent nobody expected
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        assert_eq!(rig.status(), "› / commands · @ an agent or model · ↑ earlier messages");
        rig.type_text("add rate limiting");
        assert_eq!(rig.status(), "↵ build → claude·sonnet (first choice for build work)");
        assert_eq!(rig.app.active(), 0, "nothing is sent or shown yet");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → claude·sonnet (first choice for build work · started on sonnet)");
    }

    #[test]
    fn the_preview_follows_what_is_in_the_bar() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        rig.type_text("fix the typo in the readme");
        assert_eq!(rig.status(), "↵ routine → claude·haiku (first choice for routine work)");
        for _ in 0.."fix the typo in the readme".len() {
            rig.press(KeyCode::Backspace);
        }
        assert_eq!(
            rig.status(),
            "› / commands · @ an agent or model · ↑ earlier messages",
            "an empty bar sends nothing"
        );
        rig.type_text("@codex add rate limiting");
        assert_eq!(rig.status(), "↵ build → codex (you asked for codex)");
    }

    #[test]
    fn a_follow_up_is_shown_as_staying_where_the_conversation_is() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "@codex add rate limiting", 1);
        assert_eq!(rig.status(), "› build → codex (you asked for codex)");
        rig.type_text("now cover it with tests");
        assert_eq!(rig.status(), "↵ build → codex (same conversation)");
    }

    #[test]
    fn a_message_about_to_leave_the_agent_on_screen_says_so_and_how_to_keep_it_there() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        rig.app.set_timing(Timing { conversation_idle: Duration::from_millis(700), ..quick() });
        say(&mut rig, "@codex add rate limiting", 1);
        rig.signal(Signal::Usage {
            agent: "codex".into(),
            windows: vec![Window { minutes: 10080, used_percent: 87.0, resets_at: epoch_now() + 5 * 24 * 3600 + 30 }],
        });
        rig.rest(Duration::from_millis(800));
        rig.type_text("write the release notes");
        assert_eq!(rig.status(), "↵ build → claude·sonnet (codex is 87% used with 5d to go) · @codex keeps it here");
        assert_eq!(rig.app.active(), 1, "codex stays on screen until Enter");
    }

    #[test]
    fn a_message_that_must_leave_an_agent_out_of_quota_offers_no_way_to_stay() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "add rate limiting", 0);
        rig.signal(Signal::Usage {
            agent: "claude".into(),
            windows: vec![Window { minutes: 300, used_percent: 100.0, resets_at: epoch_now() + 3600 + 30 }],
        });
        rig.type_text("now cover it with tests");
        assert_eq!(rig.status(), "↵ build → codex (claude is out of quota for another 1h)");
    }

    #[test]
    fn the_preview_names_the_model_that_will_really_run() {
        let dir = crate::workspace::testdir::TestDir::new("fake");
        let mut spec = fake_cli(dir.path(), "claude", CLAUDE_BOX);
        spec.args = vec!["--model".into(), "opus".into()];
        let mut rig = Rig::with(vec![spec], None);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.open_prompt();
        rig.type_text("fix the typo in the readme");
        assert_eq!(
            rig.status(),
            "↵ routine → claude (first choice for routine work · model not changed: the config fixes its model)"
        );
    }

    #[test]
    fn a_command_of_albs_own_is_not_shown_as_a_message() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/usage");
        assert!(!rig.status().starts_with('↵'), "{}", rig.status());
        rig.press(KeyCode::Enter);
        rig.press(KeyCode::Esc);
        rig.open_prompt();
        rig.type_text("add rate limiting");
        assert_eq!(rig.status(), "↵ build → one (first choice for build work)");
    }

    #[test]
    fn the_preview_says_so_when_nobody_can_take_the_message() {
        let mut rig = Rig::echoing();
        rig.limit("one");
        rig.limit("two");
        rig.press(KeyCode::Esc);
        rig.open_prompt();
        rig.type_text("add rate limiting");
        assert_eq!(rig.status(), "↵ no agent can take this right now · /usage shows why");
    }

    #[test]
    fn a_command_of_the_cli_typed_in_the_bar_goes_to_the_agent_on_screen() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = auto_claude(&dir, CLAUDE_BOX);
        rig.type_text("/compact");
        rig.press(KeyCode::Enter);
        rig.wait("the command", |app| app.screen_text(0).matches("/compact").count() == 2);
        assert_eq!(rig.app.focus(), Focus::Prompt);
        assert!(!rig.app.screen_text(0).contains("--model"), "a command is not a task: nothing was restarted");
    }

    /// PLANNER as a fake claude: with an input box on screen.
    fn planning_claude(dir: &crate::workspace::testdir::TestDir) -> Rig {
        let body =
            format!("printf '%s\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'\n{PLANNER}");
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", &body)], None);
        rig.wait("claude", |app| app.screen_text(0).contains("planner-ready"));
        rig.type_text("plan the cache layer");
        rig.press(KeyCode::Enter);
        rig.wait("the plan to be ready", |app| app.view().status.contains("Enter builds it"));
        rig
    }

    #[test]
    fn a_waiting_plan_is_built_with_enter_and_changed_by_typing() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = planning_claude(&dir);
        assert_eq!(
            rig.status(),
            "✓ plan saved to plans/plan-the-cache-layer.md · Enter builds it · Esc stops · or type what to change"
        );
        rig.type_text("no, use redis");
        assert_eq!(rig.app.prompt_text(), "no, use redis", "n and e are letters here, not answers");
        rig.press(KeyCode::Enter);
        rig.wait("the change to reach the planner", |app| app.screen_text(0).contains("no, use redis"));
        assert!(!rig.app.screen_text(0).contains("building-now"), "a change request is not an approval");
        assert_eq!(std::fs::read_dir(&rig.plans).unwrap().count(), 1, "the same plan file is revised");

        rig.wait("the question to come back", |app| app.view().status.contains("Enter builds it"));
        rig.press(KeyCode::Enter);
        rig.wait("the build to start", |app| app.screen_text(0).contains("building-now"));
    }

    #[test]
    fn a_waiting_plan_accepts_clear_approval_in_words() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = planning_claude(&dir);
        rig.type_text("The plan is approved build it now");
        rig.press(KeyCode::Enter);

        assert!(rig.status().starts_with("› build →"), "{}", rig.status());
        rig.wait("the build to start", |app| app.screen_text(0).contains("building-now"));
        assert!(!rig.app.screen_text(0).contains("the plan still needs approval"));
    }

    #[test]
    fn plan_approval_words_are_conservative() {
        for text in [
            "The plan is approved build it now",
            "approved",
            "looks good, go ahead",
            "yes",
            "please implement the plan",
        ] {
            assert!(clearly_approves_plan(text), "{text}");
        }
        for text in [
            "the plan is not approved; use redis",
            "looks good, but change the cache to redis",
            "what does approved mean?",
            "is the plan approved",
            "don't build it yet",
        ] {
            assert!(!clearly_approves_plan(text), "{text}");
        }
    }

    #[test]
    fn a_waiting_plan_is_dropped_with_escape() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = planning_claude(&dir);
        rig.press(KeyCode::Esc);
        assert!(rig.status().contains("nothing was built"), "{}", rig.status());
        rig.press(KeyCode::Enter);
        rig.settle();
        assert!(!rig.app.screen_text(0).contains("building-now"));
    }

    // ---- a person at the keyboard ----------------------------------------

    use crate::ui::TabNote;
    use crate::workspace::testdir::TestDir;

    /// A fake claude whose input box is up, and which shows what it is sent.
    fn ready_claude(dir: &TestDir) -> Rig {
        let mut rig = auto_claude(dir, CLAUDE_BOX);
        rig.settle();
        rig
    }

    #[test]
    fn a_slash_goes_straight_to_the_agent_so_its_own_menu_shows() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/");
        assert!(rig.status().contains("/usage") && rig.status().contains("/quit"), "{}", rig.status());
        rig.type_text("comp");
        rig.wait("the keys", |app| app.screen_text(0).contains("/comp"));
        assert_eq!(rig.app.prompt_text(), "", "nothing of it is kept in the bar");
        assert!(!rig.app.view().prompt_focused, "the cursor is in the agent's own box");
        assert!(rig.app.view().placeholder.contains("claude's"), "{}", rig.app.view().placeholder);
        assert!(rig.status().contains("claude's own command"), "{}", rig.status());

        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.focus(), Focus::Prompt, "after the command typing is alb's again");
        rig.type_text("next");
        assert_eq!(rig.app.prompt_text(), "next");
    }

    #[test]
    fn a_command_of_albs_typed_after_a_slash_is_taken_back_and_run_by_alb() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/usage");
        rig.wait("the keys", |app| app.screen_text(0).contains("/usage"));
        assert!(rig.status().contains("alb's /usage"), "{}", rig.status());
        rig.press(KeyCode::Enter);
        assert!(panel(&rig).is_some(), "alb's own usage page");
        rig.press(KeyCode::Esc);
        rig.wait("the command to be taken back", |app| !app.screen_text(0).contains("/usage"));
        assert_eq!(rig.app.focus(), Focus::Prompt);
        assert_eq!(rig.app.prompt_text(), "");
    }

    #[test]
    fn deleting_the_slash_gives_typing_back_to_the_bar() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/");
        assert_eq!(rig.app.focus(), Focus::Agent);
        rig.press(KeyCode::Backspace);
        assert_eq!(rig.app.focus(), Focus::Prompt);
        rig.type_text("hello");
        assert_eq!(rig.app.prompt_text(), "hello");
        rig.wait("the slash to be gone", |app| !app.screen_text(0).contains('/'));
        assert!(!rig.app.tabs[0].used, "nothing was said to the agent, so no conversation has begun");
    }

    #[test]
    fn a_command_given_up_says_nothing_to_the_agent() {
        // a conversation that has begun keeps later messages with its
        // agent; a command that was never sent must not begin one
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/co");
        rig.press(KeyCode::Esc);
        assert!(!rig.app.tabs[0].used, "taken back with Esc");

        rig.type_text("/co");
        rig.press(KeyCode::Down);
        rig.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(rig.app.focus(), Focus::Prompt);
        assert!(!rig.app.tabs[0].used, "cleared by the agent itself on ctrl+c");

        rig.type_text("/co");
        rig.press(KeyCode::Down);
        rig.press(KeyCode::Esc);
        assert!(!rig.app.tabs[0].used, "its menu closed with Esc");
        assert_eq!(rig.app.focus(), Focus::Agent, "what is left in its input box is for the user to deal with");
        let bar = rig.app.view().placeholder;
        assert!(bar.contains("straight to claude"), "{bar}");
    }

    #[test]
    fn escape_takes_a_half_typed_command_back() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/co");
        rig.wait("the keys", |app| app.screen_text(0).contains("/co"));
        rig.press(KeyCode::Esc);
        assert_eq!(rig.app.focus(), Focus::Prompt);
        rig.wait("it to be taken back", |app| !app.screen_text(0).contains("/co"));
        assert!(!rig.app.screen_text(0).contains("^["), "the Esc itself is alb's");
    }

    #[test]
    fn a_file_path_typed_after_a_slash_comes_back_to_the_bar_as_a_message() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/tmp");
        rig.wait("the keys", |app| app.screen_text(0).contains("/tmp"));
        assert_eq!(rig.app.focus(), Focus::Agent, "so far it may be a command");
        rig.type_text("/shot.png what is wrong here");
        assert_eq!(rig.app.prompt_text(), "/tmp/shot.png what is wrong here", "a second slash makes it a path");
        assert_eq!(rig.app.focus(), Focus::Prompt);
        rig.wait("the start of it to be taken back", |app| !app.screen_text(0).contains("/tmp"));
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("→ claude"), "{}", rig.status());
    }

    #[test]
    fn ctrl_c_takes_a_half_typed_command_back_and_quits_nothing() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/comp");
        rig.wait("the keys", |app| app.screen_text(0).contains("/comp"));
        rig.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(rig.app.focus(), Focus::Prompt);
        rig.wait("it to be taken back", |app| !app.screen_text(0).contains("/comp"));
        assert!(!rig.status().contains("again to quit"), "{}", rig.status());
        rig.key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!rig.app.should_quit(), "the first press only cleared what was typed");
        assert!(rig.status().contains("again to quit"), "{}", rig.status());
    }

    #[test]
    fn a_new_line_in_a_command_leaves_it_with_the_agent() {
        // alb counts the characters it would have to delete. A line break
        // typed into the agent's box is one it cannot count on deleting.
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/usage");
        rig.wait("the keys", |app| app.screen_text(0).contains("/usage"));
        rig.key(KeyCode::Enter, KeyModifiers::SHIFT);
        assert_eq!(rig.app.focus(), Focus::Agent, "a new line does not send");
        rig.press(KeyCode::Enter);
        assert!(panel(&rig).is_none(), "the agent got the command, alb did not run its own");
        assert_eq!(rig.app.focus(), Focus::Prompt);
    }

    #[test]
    fn once_the_agents_menu_was_used_the_command_is_the_agents_to_run() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.type_text("/usage");
        rig.press(KeyCode::Down);
        rig.wait("the arrow", |app| app.screen_text(0).contains("^[[B"));
        rig.press(KeyCode::Enter);
        assert!(panel(&rig).is_none(), "not alb's usage page: the agent's menu had the last word");
        assert_eq!(rig.app.focus(), Focus::Prompt);
    }

    #[test]
    fn switching_tabs_takes_a_half_typed_command_back() {
        let dir = TestDir::new("slash");
        let agents = vec![fake_cli(dir.path(), "claude", CLAUDE_BOX), bash("shell", "echo shell-ready; cat")];
        let mut rig = Rig::auto(agents, None);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.settle();
        rig.type_text("/co");
        rig.wait("the keys", |app| app.screen_text(0).contains("/co"));
        rig.key(KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(rig.app.active(), 1);
        rig.wait("it to be taken back", |app| !app.screen_text(0).contains("/co"));
        rig.key(KeyCode::Left, KeyModifiers::SHIFT);
        assert_eq!(rig.app.focus(), Focus::Prompt, "back on claude, typing is alb's as always");
    }

    #[test]
    fn a_slash_stays_in_the_bar_while_the_agent_has_no_input_box() {
        let dir = TestDir::new("slash");
        let slow = format!("sleep 5; {CLAUDE_BOX}");
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", &slow)], None);
        rig.type_text("/us");
        assert_eq!(rig.app.prompt_text(), "/us");
        assert!(rig.status().contains("alb's own: /usage"), "{}", rig.status());
        rig.press(KeyCode::Tab);
        assert_eq!(rig.app.prompt_text(), "/usage ", "tab completes the name");
        rig.press(KeyCode::Enter);
        assert!(panel(&rig).is_some());
    }

    #[test]
    fn a_file_path_at_the_start_of_a_message_is_a_task_like_any_other() {
        let dir = TestDir::new("slash");
        let mut rig = ready_claude(&dir);
        rig.app.handle(AppEvent::Term(Event::Paste("/tmp/shot.png what is wrong here".into())));
        assert_eq!(rig.app.prompt_text(), "/tmp/shot.png what is wrong here", "a pasted slash is text for the bar");
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("→ claude"), "{}", rig.status());
    }

    #[test]
    fn the_up_arrow_brings_earlier_messages_back_into_the_bar() {
        let dir = TestDir::new("history");
        let mut rig = ready_claude(&dir);
        rig.type_text("first task");
        rig.press(KeyCode::Enter);
        rig.wait("the first task", |app| app.screen_text(0).contains("first task"));
        rig.settle();
        rig.type_text("second task");
        rig.press(KeyCode::Enter);
        rig.wait("the second task", |app| app.screen_text(0).contains("second task"));
        rig.settle();

        rig.type_text("dra");
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "second task");
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task");
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task", "there is nothing older");
        rig.press(KeyCode::Down);
        rig.press(KeyCode::Down);
        assert_eq!(rig.app.prompt_text(), "dra", "what was being typed comes back");
        assert!(!rig.app.screen_text(0).contains("^[[A"), "the agent saw none of the arrows");
    }

    #[test]
    fn up_in_the_empty_bar_is_albs_even_before_anything_was_sent() {
        // the CLI's own history would land in its input box, where alb's
        // next message would be pasted on top of it
        let dir = TestDir::new("history");
        let mut rig = ready_claude(&dir);
        rig.press(KeyCode::Up);
        rig.settle();
        assert!(!rig.app.screen_text(0).contains("^[[A"));
        assert!(rig.status().contains("no earlier messages"), "{}", rig.status());
    }

    /// A fake claude with one message already sent, so there is something
    /// for the up arrow to bring back.
    fn claude_with_one_message(dir: &TestDir) -> Rig {
        let mut rig = ready_claude(dir);
        rig.type_text("first task");
        rig.press(KeyCode::Enter);
        rig.wait("the first task", |app| app.screen_text(0).contains("first task"));
        rig.settle();
        rig
    }

    #[test]
    fn the_up_arrow_brings_back_messages_and_not_albs_own_short_commands() {
        // after a restart the last thing typed was /quit; what is wanted
        // back is the last message
        let dir = TestDir::new("history");
        let mut rig = claude_with_one_message(&dir);
        for command in ["/usage", "/help", "/pin claude", "/unpin"] {
            rig.app.handle(AppEvent::Term(Event::Paste(command.into())));
            rig.press(KeyCode::Enter);
            rig.press(KeyCode::Esc);
        }
        assert_eq!(rig.app.prompt_text(), "");
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task");
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task", "nothing older");
    }

    #[test]
    fn a_loop_and_a_command_of_the_agents_are_worth_bringing_back() {
        let dir = TestDir::new("history");
        let mut rig = ready_claude(&dir);
        rig.app.handle(AppEvent::Term(Event::Paste("/compact".into())));
        rig.press(KeyCode::Enter);
        rig.wait("the command", |app| app.screen_text(0).contains("/compact"));
        rig.settle();
        rig.app.handle(AppEvent::Term(Event::Paste("/loop every 10m: run the tests".into())));
        rig.press(KeyCode::Enter);
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "/loop every 10m: run the tests");
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "/compact");
    }

    #[test]
    fn while_a_list_of_the_agents_is_walked_the_up_arrow_goes_to_it_too() {
        // the left arrow opens a list in Claude Code with its input box
        // still on screen; up and down move in that list
        let dir = TestDir::new("arrows");
        let mut rig = claude_with_one_message(&dir);
        rig.press(KeyCode::Left);
        rig.wait("the left arrow", |app| app.screen_text(0).contains("^[[D"));
        rig.press(KeyCode::Up);
        rig.wait("the up arrow", |app| app.screen_text(0).contains("^[[A"));
        assert_eq!(rig.app.prompt_text(), "", "not a moment to bring an earlier message back");

        // any other key ends the walk: here Esc, which closes such a list
        rig.press(KeyCode::Esc);
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task");
    }

    #[test]
    fn an_arrow_pressed_a_while_ago_no_longer_claims_the_up_arrow() {
        let dir = TestDir::new("arrows");
        let mut rig = claude_with_one_message(&dir);
        rig.app.timing.arrows_stay = Duration::from_millis(60);
        rig.press(KeyCode::Left);
        rig.rest(Duration::from_millis(140));
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task");
    }

    #[test]
    fn one_down_too_many_on_the_way_out_of_history_stays_with_alb() {
        // passed on, it would make the next up arrow the agent's, and the
        // agent would put its own earlier message into its input box
        let dir = TestDir::new("arrows");
        let mut rig = claude_with_one_message(&dir);
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task");
        rig.press(KeyCode::Down);
        assert_eq!(rig.app.prompt_text(), "");
        rig.press(KeyCode::Down);
        rig.settle();
        assert!(!rig.app.screen_text(0).contains("^[[B"), "the agent did not get it");
        rig.press(KeyCode::Up);
        assert_eq!(rig.app.prompt_text(), "first task", "the arrows are still alb's");

        rig.press(KeyCode::Down);
        rig.press(KeyCode::Down);
        rig.press(KeyCode::Down);
        rig.wait("a third press, which is meant for the agent", |app| app.screen_text(0).contains("^[[B"));
    }

    #[test]
    fn arrows_move_inside_a_message_of_several_lines_before_they_reach_for_history() {
        let dir = TestDir::new("history");
        let mut rig = ready_claude(&dir);
        rig.app.handle(AppEvent::Term(Event::Paste("one\ntwo".into())));
        rig.press(KeyCode::Up);
        rig.press(KeyCode::Char('X'));
        assert_eq!(rig.app.prompt_text(), "oneX\ntwo");
        rig.press(KeyCode::Down);
        rig.press(KeyCode::Char('Y'));
        assert_eq!(rig.app.prompt_text(), "oneX\ntwoY");
        rig.key(KeyCode::Char('j'), CTRL);
        rig.press(KeyCode::Char('Z'));
        assert_eq!(rig.app.prompt_text(), "oneX\ntwoY\nZ", "ctrl+j starts a new line too");
    }

    #[test]
    fn help_is_a_page_of_its_own_that_fits_a_small_screen() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/help");
        rig.press(KeyCode::Enter);
        let lines = panel(&rig).expect("the help page");
        let text = lines.join("\n");
        assert!(lines[0].contains("alb"), "{text}");
        for word in ["@", "/pin", "ctrl+\\", "/usage", "/quit", "shift+←", "/loop every", "tab completes"] {
            assert!(text.contains(word), "{word} is missing from\n{text}");
        }
        assert!(lines.iter().all(|line| line.chars().count() <= 78), "every line fits 80 columns:\n{text}");
        assert!(!text.contains("more ·"), "all of it shows on a screen of 24 rows:\n{text}");
        assert!(lines.last().is_some_and(|line| line.contains("/quit")), "{text}");
        // The key that closes the page does nothing else, and the bar
        // says so instead of asking for a message.
        let bar = rig.app.view().placeholder;
        assert!(bar.contains("closes") && !bar.contains("scroll"), "{bar}");
        rig.press(KeyCode::Char('x'));
        assert!(panel(&rig).is_none(), "any key closes it");
        assert_eq!(rig.app.prompt_text(), "");
    }

    #[test]
    fn help_fits_a_screen_of_24_rows_when_typing_goes_through_alb_too() {
        let dir = TestDir::new("help");
        let mut rig = ready_claude(&dir);
        rig.type_text("/help");
        rig.press(KeyCode::Enter);
        let lines = panel(&rig).expect("the help page");
        let text = lines.join("\n");
        for word in ["shift+enter", "/loop every", "tab completes", "its own menu", "↑ ↓"] {
            assert!(text.contains(word), "{word} is missing from\n{text}");
        }
        // what is new to someone who knows the CLIs: the choice shows
        // before Enter, and the usage page says where a task would go
        for word in ["shown as you type", "who gets a new task", "a line for its shell"] {
            assert!(text.contains(word), "{word} is missing from\n{text}");
        }
        assert!(lines.iter().all(|line| line.chars().count() <= 78), "every line fits 80 columns:\n{text}");
        assert!(!text.contains("more ·"), "all of it shows on a screen of 24 rows:\n{text}");
        assert!(lines.last().is_some_and(|line| line.contains("/quit")), "{text}");
    }

    #[test]
    fn the_bottom_lines_say_what_can_be_typed_and_where_help_is() {
        let dir = TestDir::new("idle");
        let mut rig = ready_claude(&dir);
        let view = rig.app.view();
        assert!(view.placeholder.contains("alb picks the agent and model"), "{}", view.placeholder);
        for sign in ["/", "@", "↑"] {
            assert!(view.status.contains(sign), "{sign} is missing from {}", view.status);
        }
        assert!(!view.status.contains("picks the agent"), "said once is enough: {}", view.status);
        assert!(view.hint.starts_with("/help"), "{}", view.hint);

        rig.type_text("first task");
        rig.press(KeyCode::Enter);
        rig.wait("the task", |app| app.screen_text(0).contains("first task"));
        rig.settle();
        let view = rig.app.view();
        assert!(view.status.contains("→ claude"), "{}", view.status);
        assert!(view.hint.starts_with("/help"), "help is one key away at any time: {}", view.hint);
    }

    #[test]
    fn a_page_taller_than_the_screen_scrolls_with_the_arrows() {
        let mut rig = Rig::echoing();
        rig.app.handle(AppEvent::Term(Event::Resize(80, 10)));
        rig.open_prompt();
        rig.type_text("/help");
        rig.press(KeyCode::Enter);
        let first = panel(&rig).expect("the help page");
        assert_eq!(first.len(), 7, "as many lines as the agent's screen has rows");
        assert!(first[6].contains("more"), "{:?}", first[6]);
        let bar = rig.app.view().placeholder;
        assert!(bar.contains("scroll") && bar.contains("closes"), "{bar}");

        rig.press(KeyCode::Down);
        let second = panel(&rig).expect("still open: the arrow scrolled it");
        assert_eq!(second[0], first[1]);
        rig.press(KeyCode::Up);
        assert_eq!(panel(&rig).expect("still open")[0], first[0]);
        rig.press(KeyCode::End);
        let last = panel(&rig).expect("still open");
        assert!(last[6].contains("/quit"), "the end of the page: {:?}", last[6]);
        rig.mouse(MouseEventKind::ScrollUp, 10, 4);
        assert_ne!(panel(&rig).expect("the wheel scrolls it too")[6], last[6]);
        rig.press(KeyCode::Char('q'));
        assert!(panel(&rig).is_none());
    }

    #[test]
    fn shift_and_an_arrow_shows_the_tab_to_the_left_or_right() {
        let mut rig = Rig::echoing();
        rig.key(KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(rig.app.active(), 1);
        rig.key(KeyCode::Right, KeyModifiers::SHIFT);
        assert_eq!(rig.app.active(), 0, "after the last tab comes the first");
        rig.key(KeyCode::Left, KeyModifiers::SHIFT);
        assert_eq!(rig.app.active(), 1);
    }

    #[test]
    fn tab_and_pin_on_their_own_mean_the_next_tab_and_this_agent() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("/tab");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.app.active(), 1);
        rig.open_prompt();
        rig.type_text("/pin");
        rig.press(KeyCode::Enter);
        assert!(rig.status().contains("pinned to two"), "{}", rig.status());
    }

    #[test]
    fn typing_an_at_lists_agents_and_tab_completes_the_name() {
        let mut rig = Rig::echoing();
        rig.open_prompt();
        rig.type_text("@");
        assert!(rig.status().contains("@one") && rig.status().contains("@two"), "{}", rig.status());
        rig.type_text("tw");
        rig.press(KeyCode::Tab);
        assert_eq!(rig.app.prompt_text(), "@two ");
        assert_eq!(rig.app.active(), 0, "tab completed the name and did not change tabs");
        assert!(!rig.status().contains("@one"), "the list goes once the name is whole: {}", rig.status());
    }

    /// Two agents; the second works for most of a second after its first line.
    fn one_idle_one_busy() -> Rig {
        let busy = "echo two-ready; read line; for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16; do echo tick$i; sleep 0.05; done; echo all-done; cat";
        let mut rig = Rig::new(vec![bash("one", "echo one-ready; cat"), bash("two", busy)]);
        rig.wait("one", |app| app.screen_text(0).contains("one-ready"));
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        rig.wait("two", |app| app.screen_text(1).contains("two-ready"));
        rig.type_text("go");
        rig.press(KeyCode::Enter);
        rig.key(KeyCode::Char('1'), KeyModifiers::ALT);
        rig
    }

    #[test]
    fn a_tab_out_of_view_says_when_its_agent_is_working_and_when_it_is_done() {
        let mut rig = one_idle_one_busy();
        rig.wait("the working mark", |app| app.view().tabs[1].note == TabNote::Working);
        rig.wait("the finished mark", |app| app.view().tabs[1].note == TabNote::Finished);
        assert!(rig.app.screen_text(1).contains("all-done"));
        assert_eq!(rig.app.view().tabs[0].note, TabNote::Quiet);
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        assert_eq!(rig.app.view().tabs[1].note, TabNote::Quiet, "looked at: nothing left to say");
    }

    #[test]
    fn the_app_asks_to_be_woken_when_a_working_agent_falls_silent() {
        // the real main loop sleeps until `next_deadline`; without a
        // wake-up the mark would say "working" until the next key press
        let mut rig = one_idle_one_busy();
        let give_up = Instant::now() + Duration::from_secs(8);
        while rig.app.view().tabs[1].note != TabNote::Finished {
            assert!(Instant::now() < give_up, "never woken to notice that the agent is done");
            let wait = rig
                .app
                .next_deadline()
                .map_or(Duration::from_secs(10), |at| at.saturating_duration_since(Instant::now()));
            if let Ok(event) = rig.rx.recv_timeout(wait) {
                rig.app.handle(event);
            }
            rig.app.tick(Instant::now());
        }
    }

    #[test]
    fn a_tab_out_of_view_says_when_its_agent_is_asking_something() {
        let dir = TestDir::new("notes");
        let agents =
            vec![fake_cli(dir.path(), "claude", ASKS_AFTER_FIRST_LINE), bash("shell", "echo shell-ready; cat")];
        let mut rig = Rig::auto(agents, None);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        rig.type_text("go");
        rig.press(KeyCode::Enter);
        rig.wait("the question", |app| app.screen_text(0).contains("Allow this command?"));
        rig.key(KeyCode::Char('2'), KeyModifiers::ALT);
        rig.wait("the mark", |app| app.view().tabs[0].note == TabNote::Asking);
    }

    #[test]
    fn a_message_on_its_way_is_shown_in_the_bar_until_the_agent_has_it() {
        let dir = TestDir::new("outbox");
        let slow = format!("sleep 0.6; {CLAUDE_BOX}");
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", &slow)], None);
        rig.type_text("fix the flaky test");
        rig.press(KeyCode::Enter);
        let shown = rig.app.view().placeholder;
        assert!(shown.contains("fix the flaky test") && shown.contains("claude"), "{shown}");
        rig.wait("the task", |app| app.screen_text(0).contains("fix the flaky test"));
        rig.settle();
        assert!(!rig.app.view().placeholder.contains("fix the flaky test"), "{}", rig.app.view().placeholder);
    }

    #[test]
    fn usage_has_a_short_wording_for_a_narrow_screen() {
        let mut rig = Rig::echoing();
        let window = |used| Window { minutes: 300, used_percent: used, resets_at: epoch_now() + 7800 };
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![window(40.0)] });
        rig.signal(Signal::Usage { agent: "two".into(), windows: vec![window(70.0)] });
        let shown: Vec<String> = rig.app.view().usage.iter().map(|wording| ui::usage_words(wording)).collect();
        assert_eq!(shown, ["one ▄ 40% · two ▆ 70%", "one ▄ 40%"]);
    }

    #[test]
    fn a_subscription_that_is_refused_reads_100_percent() {
        // asked for on 2026-12-04: "out" in the readout was not understood,
        // and a full gauge at 100% needs no explaining
        let mut rig = Rig::echoing();
        let window = Window { minutes: 300, used_percent: 80.0, resets_at: epoch_now() + 3600 };
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![window] });
        rig.limit("one");
        let view = rig.app.view();
        assert_eq!(ui::usage_words(&view.usage[0]), "one █ 100%");
        assert_eq!(view.usage[0][0].standing, Standing::Out);
    }

    #[test]
    fn the_readout_says_when_a_subscription_will_not_last_its_window() {
        let mut rig = Rig::echoing();
        // a fifth of the week's quota gone in its first day
        let window = Window { minutes: 10_080, used_percent: 20.0, resets_at: epoch_now() + 6 * 86_400 };
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![window] });
        assert_eq!(rig.app.view().usage[0][0].standing, Standing::Early);
    }

    #[test]
    fn a_click_on_any_row_of_a_tall_message_puts_typing_in_the_bar() {
        let mut rig = Rig::echoing();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        rig.open_prompt();
        rig.app.handle(AppEvent::Term(Event::Paste("one\ntwo\nthree".into())));
        rig.press(KeyCode::Esc);
        assert_eq!(rig.app.focus(), Focus::Agent);
        terminal.draw(|frame| rig.app.draw(frame)).unwrap();
        // the bar is three rows tall: rows 20 to 22 of 24
        rig.mouse(MouseEventKind::Down(MouseButton::Left), 30, 20);
        assert_eq!(rig.app.focus(), Focus::Prompt);
    }
}
