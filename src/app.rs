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
use crate::keys::{KeyModes, MouseEncoding, encode_key, encode_mouse, encode_paste};
use crate::limits::screen_signal;
use crate::pane::{Pane, PaneEvent, SpawnSpec};
use crate::prompt::{PromptLine, Submission, Target, parse_submission};
use crate::quota::{Health, Quotas, Signal};
use crate::ready::input_ready;
use crate::router::{Ask, Candidate, Decision, Router, TaskType};
use crate::talk::Talk;
use crate::term::{Emulator, HostColors};
use crate::transcript::{MOVED_NOTE, PLAN_NOTE};
use crate::ui::{self, Body, Selection, TabMark, TabView, View};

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
    /// Since when the input box has been showing without a break.
    ready_since: Option<Instant>,
    last_output: Option<Instant>,
    /// Since when this agent has been drawing without its input box.
    box_gone_since: Option<Instant>,
    /// The input box has been on screen at least once since the start.
    seen_ready: bool,
    /// Whether the conversation in this session is still going.
    talk: Talk,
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
    /// Pages to scroll back: 1 is older, -1 is newer.
    Scroll(isize),
}

/// Keys alb keeps for itself whichever part has focus. Chosen so that none
/// of them is a key claude, codex or agy uses. Function keys are not on the
/// list for that reason: codex opens its warnings with F2.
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
        KeyCode::PageUp if mods == KeyModifiers::SHIFT => Some(Hotkey::Scroll(1)),
        KeyCode::PageDown if mods == KeyModifiers::SHIFT => Some(Hotkey::Scroll(-1)),
        _ => None,
    }
}

const HELP: &str = "ctrl+\\ prompt bar · tab there: next agent · @agent or @model before a task · /pin <agent> /unpin · /usage · /loop every 10m: <task> · shift+pgup/pgdn scroll · /quit /restart /tab /mouse";
const HELP_AUTO: &str = "type and Enter: alb picks agent and model · ctrl+\\ one message straight to the agent · @agent or @model first · /pin <agent> /unpin · /usage · /loop every 10m: <task> · alt+1-9 tabs · shift+pgup/pgdn scroll · /quit /restart /tab /mouse";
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
    /// The usage dashboard is covering the agent's screen.
    dashboard: bool,
    /// How many tasks alb has sent to each agent since it started.
    sent: Vec<(String, u32)>,
    jobs: Vec<Job>,
    jobs_started: u32,
    /// The list of loops is covering the agent's screen.
    loops_panel: bool,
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
        let Env { colors, cwd, plans_dir, watch, repo_root, state_file } = env;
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
                ready_since: None,
                last_output: None,
                box_gone_since: None,
                seen_ready: false,
                talk: Talk::default(),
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
            dashboard: false,
            sent: Vec::new(),
            jobs: Vec::new(),
            jobs_started: 0,
            loops_panel: false,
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
        changed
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
        // One figure per subscription: how full its fullest window is.
        let figure = |key: &str| match (self.quotas.health(key, now), self.quotas.used_percent(key, now)) {
            (Health::Cooling, _) => Some("out".to_string()),
            (_, Some(used)) => Some(format!("{used}%")),
            _ => None,
        };
        let mut usage: Vec<String> = Vec::new();
        for tab in &self.tabs {
            let name = &tab.spec.name;
            usage.extend(figure(name).map(|shown| format!("{name} {shown}")));
            let mut shown_already: Vec<String> = Vec::new();
            for family in self.quotas.families(name) {
                // Families that share one allowance report the same figure.
                if let Some(shown) = figure(&format!("{name}:{family}"))
                    && !shown_already.contains(&shown)
                {
                    usage.push(format!("{name} {family} {shown}"));
                    shown_already.push(shown);
                }
            }
        }
        let usage = usage.join(" · ");
        let tabs = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, tab)| TabView {
                name: match &tab.model {
                    Some(model) => format!("{}·{model}", tab.spec.name),
                    None => tab.spec.name.clone(),
                },
                mark: if i == self.active { TabMark::Active } else { TabMark::Idle },
                running: tab.running(),
                attention: tab.attention,
                health: self.tab_health(tab, now),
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
                placeholder: String::new(),
            };
        };
        let name = &tab.spec.name;

        let auto = self.auto_tab();
        let bar_has_cursor = self.bar_has_cursor(Instant::now());
        let plan_waits = self.plan_question().is_some();
        let plan_question = self.handoff_notice().or_else(|| self.plan_question());
        let asking = plan_question.is_some();
        let (status, status_is_notice) = match (&self.notice, plan_question, &tab.state) {
            (_, Some(question), _) if self.handoff.is_some() => (question, true),
            (Some(notice), ..) => (notice.text.clone(), true),
            (None, Some(question), _) => (question, true),
            (None, None, TabState::Running) => match (tab.emu.scrollback_offset(), &tab.why) {
                (0, Some(why)) => (format!("› {why}"), false),
                (0, None) if auto => ("› alb picks the agent and model for each message".to_string(), false),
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
            (Focus::Prompt, false, true) => format!("ctrl+\\ straight to {name}"),
            (Focus::Prompt, false, false) => "enter send · tab next agent · esc back".to_string(),
        };
        // What an empty prompt bar says: where typing goes right now.
        let placeholder = match (auto, self.focus) {
            (true, Focus::Prompt) if !bar_has_cursor => format!("{name} is asking · your keys go to it"),
            (true, Focus::Prompt) if plan_waits => "type what to change in the plan".to_string(),
            (true, Focus::Prompt) => "type here · alb picks the agent and model".to_string(),
            (true, Focus::Agent) => format!("typing goes straight to {name} · Enter or ctrl+\\ returns to alb"),
            (false, Focus::Agent) => "ctrl+\\ to type a new task".to_string(),
            (false, Focus::Prompt) => String::new(),
        };
        let body = match &tab.state {
            _ if self.dashboard => Body::Panel(self.usage_report(now)),
            _ if self.loops_panel => Body::Panel(self.loops_report()),
            TabState::Failed(reason) => Body::Message(format!(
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
            placeholder,
        }
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        let drawn = ui::draw(frame, &self.view());
        self.tab_hitboxes = drawn.tab_hitboxes;
        self.sync_host_chrome();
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
        let tab = self.tabs.get(self.active).filter(|tab| tab.running())?;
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
            _ if empty => true,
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
            self.report_focus(self.active, false);
            self.active = index;
            self.selection = None;
            self.selecting = false;
            self.report_focus(index, true);
        }
        self.tabs[index].attention = false;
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

        // Any key puts the dashboard away, and that is all it does.
        if self.dashboard || self.loops_panel {
            self.dashboard = false;
            self.loops_panel = false;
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
                Hotkey::TogglePrompt => {
                    self.focus = match self.focus {
                        Focus::Agent => Focus::Prompt,
                        Focus::Prompt => Focus::Agent,
                    };
                }
                Hotkey::Tab(index) => self.show_tab(index),
                Hotkey::Scroll(pages) => self.page(pages),
            }
            return;
        }
        let auto = self.auto_tab();
        // ctrl+c twice means "get me out". While one of the CLIs has the
        // keys, its own answer to the second press is to exit, which
        // leaves alb open on a dead tab. So the first press goes to the
        // CLI as always, and a second one right after it is alb's.
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let with_agent = self.focus == Focus::Agent || self.key_is_for_agent(&key, Instant::now());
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
                }
            }
            Focus::Prompt if auto && self.key_is_for_agent(&key, Instant::now()) => self.key_to_agent(key),
            Focus::Prompt => self.key_to_prompt(key, quit_was_armed.is_some()),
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
        if self.focus == Focus::Agent || key.code == KeyCode::Enter {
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

        match key.code {
            // As in the CLIs: a new line in the message, not "send".
            KeyCode::Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => self.prompt.insert_char('\n'),
            KeyCode::Enter => self.submit(),
            KeyCode::Esc => self.focus = Focus::Agent,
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
            KeyCode::Char('u') if ctrl && self.prompt.is_empty() => self.dashboard = true,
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
    }

    fn on_paste(&mut self, text: &str) {
        self.selection = None;
        if self.bar_has_cursor(Instant::now()) {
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
        match parse_submission(self.prompt.text(), &names, &models) {
            Submission::Empty => self.focus = self.home(),
            Submission::Task { target, text } => self.dispatch(target, text),
            Submission::Pin(name) => {
                if names.contains(&name) {
                    self.notify(format!("pinned to {name} · /unpin lets alb choose again"), Duration::from_secs(5));
                    self.pin = Some(name);
                    self.prompt.clear();
                    self.focus = self.home();
                } else {
                    self.notify(format!("no agent called {name}"), Duration::from_secs(4));
                }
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
                self.loops_panel = true;
                self.prompt.clear();
                self.focus = self.home();
            }
            Submission::Usage => {
                self.dashboard = true;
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
                    None => self.notify(format!("no agent called {which}"), Duration::from_secs(4)),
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
                self.notify(if self.cfg.auto { HELP_AUTO } else { HELP }, Duration::from_secs(15));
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
            Some(tab) => self.quotas.unavailable(&candidate.agent, now).or_else(|| {
                let family = family_key(tab.spec.kind(), &candidate.agent, candidate.model.as_deref())?;
                self.quotas.unavailable(&family, now)
            }),
        }
    }

    /// The share of quota a choice has left, from 0 to 1.
    fn remaining(&self, candidate: &Candidate) -> f32 {
        let now = epoch_now();
        let whole = self.quotas.remaining(&candidate.agent, now);
        let kind = self.tabs.iter().find(|tab| tab.spec.name == candidate.agent).map(|tab| tab.spec.kind());
        match kind.and_then(|kind| family_key(kind, &candidate.agent, candidate.model.as_deref())) {
            Some(family) => whole.min(self.quotas.remaining(&family, now)),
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
                |candidate| self.remaining(candidate),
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
        let family = match &signal {
            Signal::LoginNeeded { .. } => None,
            _ => self
                .tabs
                .iter()
                .find(|tab| tab.spec.name == signal.agent())
                .and_then(|tab| family_key(tab.spec.kind(), &tab.spec.name, tab.model.as_deref())),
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
        let mut section = |label: String, rows: Vec<String>| {
            for (i, row) in rows.iter().enumerate() {
                let label = if i == 0 { label.as_str() } else { "" };
                lines.push(format!("{label:<LABEL$}{row}"));
            }
        };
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
            .choose(task, ask, |choice| self.unavailable(choice), |choice| self.remaining(choice))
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

        let state = self.state_file();
        let reason = if handoff.reason == "hit its limit" { "hit its usage limit" } else { "lost its sign-in" };
        let mut typed = format!("You are taking over from another coding agent ({from}), which {reason}. ");
        typed.push_str(&match &state {
            Some(file) => format!(
                "First read {} for where the work stands, and check git status and git diff for changes already made. ",
                file.display()
            ),
            None => "First check git status and git diff for changes already made. ".to_string(),
        });
        typed.push_str(&match (&request, &state) {
            (Some(request), _) => format!("Then carry on with this request: {request}"),
            (None, Some(_)) => "Then carry on with the latest request in that file.".to_string(),
            (None, None) => "Then say what you found and wait for instructions.".to_string(),
        });
        self.send_task(&decision, "handoff", typed, request.unwrap_or_default());
    }

    /// A task from the prompt bar: decide who gets it, then hand it over.
    fn dispatch(&mut self, target: Option<Target>, text: String) {
        // A CLI's own command (/compact, /model ...) is for the agent on
        // screen. It is not a task and is not routed.
        if target.is_none() && text.starts_with('/') {
            let index = self.active;
            if !self.tabs.get(index).is_some_and(Tab::running) {
                self.notify("that agent is not running · Enter in its tab starts it", Duration::from_secs(5));
                return;
            }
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

        let task = self.router.classify(&text);
        let (agent, model) = match &target {
            Some(Target::Agent(name)) => (Some(name.as_str()), None),
            Some(Target::Model(name)) => (None, Some(name.as_str())),
            None => (None, None),
        };
        // With every message going through alb, most are follow-ups: they
        // belong with the agent that already holds the conversation. Once
        // that conversation has gone quiet the message is a new task, and
        // goes wherever the most quota is left.
        let holder = if self.cfg.auto { self.holder() } else { None };
        let stay = holder.as_deref().filter(|_| self.conversation_is_live());
        let ask = Ask { pin: self.pin.as_deref(), agent, model, stay, ..Ask::default() };
        let Some(decision) =
            self.router.choose(task, ask, |choice| self.unavailable(choice), |choice| self.remaining(choice))
        else {
            self.notify("no agent can take this task right now", Duration::from_secs(6));
            return;
        };
        // The conversation moves to another agent: tell it where to look.
        let context = holder
            .filter(|from| *from != decision.candidate.agent)
            .map_or(String::new(), |from| self.moved_note(&from));
        if task == TaskType::Plan {
            self.begin_plan(&decision, text, &context);
        } else {
            self.send_task(&decision, task.label(), format!("{text}{context}"), text);
        }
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

    /// What a message carries when it leaves the agent that has the
    /// conversation: the next agent starts without it.
    fn moved_note(&self, from: &str) -> String {
        let look = match self.state_file() {
            Some(file) => format!(
                "first read {} for where the work stands, and check git status and git diff for changes already made",
                file.display()
            ),
            None => "check git status and git diff for changes already made".to_string(),
        };
        format!("\n\n{MOVED_NOTE} ({from}). If the request depends on it, {look}.)")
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

        let mut shown = candidate.label();
        let mut note = String::new();
        if self.tabs[index].running() {
            self.show_tab(index);
            let busy_for = self.timing.plan_quiet;
            let tab = &self.tabs[index];
            if let Some(model) = &candidate.model
                && tab.model.as_ref() != Some(model)
            {
                let name = &tab.spec.name;
                let kind = tab.spec.kind();
                let fixed_in_config = tab.spec.args.iter().any(|arg| arg == "--model" || arg == "-m");
                // A model is changed by restarting the program. With nothing
                // said yet that costs nothing. Otherwise the conversation
                // must survive: only Claude Code can pick a session back up
                // by id, only when alb knows the id, and never while work is
                // in flight that a restart would throw away.
                let blocker = if fixed_in_config {
                    Some("the config fixes its model".to_string())
                } else if kind == AgentKind::Other {
                    Some(format!("{name} takes no model"))
                } else if !tab.used {
                    None
                } else if kind != AgentKind::Claude {
                    Some(format!("{name} cannot change model in a running session"))
                } else if tab.last_output.is_some_and(|at| at.elapsed() < busy_for) {
                    Some(format!("{name} is busy"))
                } else if tab.session_id.is_none() {
                    Some("alb cannot name this session".to_string())
                } else {
                    None
                };
                match blocker {
                    Some(reason) => {
                        shown = match &tab.model {
                            Some(current) => format!("{name}·{current}"),
                            None => name.clone(),
                        };
                        note = format!(" · model not changed: {reason}");
                    }
                    None => {
                        // Claude Code refuses to resume a session in which
                        // nothing was said, so ask whether anything was.
                        let empty = tab.session_id.as_deref().is_some_and(|id| {
                            self.watch.as_ref().and_then(|watch| watch.has_conversation(&tab.spec, id)) == Some(false)
                        });
                        let keep_conversation = tab.used && !empty;
                        note = if keep_conversation && decision.why == "same conversation" {
                            format!(" · now on {model}")
                        } else if keep_conversation {
                            format!(" · same conversation, now on {model}")
                        } else {
                            format!(" · started on {model}")
                        };
                        self.tabs[index].model = Some(model.clone());
                        self.launch(index, keep_conversation);
                    }
                }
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
                    tab.write(encode_paste(&text, tab.emu.screen().bracketed_paste()));
                    tab.not_before = Some(now + SUBMIT_DELAY);
                }
                Step::Enter => {
                    tab.write(b"\r".to_vec());
                    tab.not_before = Some(now + Duration::from_millis(300));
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
        if let Some(text) = tab.task_text.take() {
            self.prompt.set(&text);
            self.focus = Focus::Prompt;
        }
        if self.plan.as_ref().is_some_and(|plan| plan.tab == index) {
            self.plan = None;
        }
        let message = if stopped {
            format!("{name} is not running · your task is back in the prompt bar")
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
        let Some(decision) = self.router.choose(
            TaskType::Build,
            ask,
            |choice| self.unavailable(choice),
            |choice| self.remaining(choice),
        ) else {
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
            if areas.prompt.contains(at) {
                self.focus = Focus::Prompt;
                return;
            }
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
            self.focus = self.home();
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
        assert!(text.contains("one") && text.contains("█████████░░░  75%"), "{text}");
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
        let window = Window { minutes: 300, used_percent: 95.0, resets_at: epoch_now() + 3600 };
        rig.signal(Signal::Usage { agent: "one".into(), windows: vec![window] });
        assert_eq!(rig.app.view().usage, "one 95%");
        rig.open_prompt();
        rig.type_text("add rate limiting");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› build → two (more quota left than one at 5%)");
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
        assert!(rig.status().starts_with("› routine → codex (agy is out of quota"), "{}", rig.status());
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
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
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
        assert!(rig.status().contains("alb picks"), "{}", rig.status());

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
        rig.press(KeyCode::Up);
        rig.wait("the arrow", |app| app.screen_text(0).contains("^[[A"));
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
    fn a_follow_up_moves_to_another_agent_with_a_note_when_quota_runs_low() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "add rate limiting", 0);
        rig.signal(Signal::Usage {
            agent: "claude".into(),
            windows: vec![Window { minutes: 300, used_percent: 90.0, resets_at: epoch_now() + 3600 }],
        });

        say(&mut rig, "now cover it with tests", 1);
        assert_eq!(rig.app.active(), 1);
        assert_eq!(rig.status(), "› build → codex (more quota left than claude at 10%)");
        let screen = rig.app.screen_text(1);
        assert!(screen.contains("another coding agent (claude)"), "{screen}");
        assert!(!rig.app.screen_text(0).contains("cover it with tests"));
    }

    #[test]
    fn a_follow_up_can_change_model_without_leaving_the_conversation() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let (watch, seen) = watched();
        let mut rig = Rig::auto(vec![fake_cli(dir.path(), "claude", CLAUDE_BOX)], watch);
        rig.wait("claude", |app| app.screen_text(0).contains("❯"));
        say(&mut rig, "add rate limiting", 0);
        rig.type_text("fix the typo in the readme");
        rig.press(KeyCode::Enter);
        assert_eq!(rig.status(), "› routine → claude·haiku (same conversation · now on haiku)");
        rig.wait("the restart", |app| app.screen_text(0).contains("args: --model haiku --resume abc"));
        assert_eq!(*seen.lock().unwrap(), ["claude", "claude", "claude resumes abc"]);
    }

    #[test]
    fn the_first_message_to_a_fresh_agent_carries_no_note() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        say(&mut rig, "@codex add rate limiting", 1);
        assert!(!rig.app.screen_text(1).contains("another coding agent"), "{}", rig.app.screen_text(1));
    }

    #[test]
    fn after_a_long_silence_the_next_message_is_a_new_task() {
        let dir = crate::workspace::testdir::TestDir::new("auto");
        let mut rig = claude_and_codex(&dir);
        rig.app.set_timing(Timing { conversation_idle: Duration::from_millis(700), ..quick() });
        say(&mut rig, "@codex add rate limiting", 1);

        // nobody says anything for a while: that conversation is over, and
        // the next message goes wherever the router would send a new task
        rig.rest(Duration::from_millis(800));
        say(&mut rig, "write the release notes", 0);
        assert_eq!(rig.app.active(), 0);
        assert!(rig.status().starts_with("› build → claude·sonnet (first choice for build work"), "{}", rig.status());
        // the earlier talk was with codex, and claude is told where to look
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
}
