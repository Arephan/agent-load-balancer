use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
    EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use ratatui::DefaultTerminal;

use alb::app::{App, AppEvent, Env, SessionWatch};
use alb::config::{AgentKind, Config};
use alb::mirror::{Mirror, MirrorPaths, UsageCapture};
use alb::term::HostColors;
use alb::transcript::agy_usage;
use alb::workspace::Workspace;
use alb::{host, memory};

const USAGE: &str = "\
alb: one terminal for all your AI coding subscriptions

Usage: alb [--config <file>]

Runs the official claude, codex and agy programs as tabs. Each one runs
exactly as it does in your own terminal, with your own login.

  type and press Enter alb picks the agent and model for every message.
                       Planning, building and routine work each have an
                       order of choices; the status line says who and why.
                       A new task goes to the subscription with the most
                       quota left, the order of choices deciding when they
                       are about even, so all of them are used.
                       A follow-up stays with the agent that holds the
                       conversation while that agent has quota to spare.
                       After 15 minutes without a word or any work the
                       next message is a new task.
                       A plan is saved to a file and waits for your Enter
                       before anything is built.
                       A message that leaves the agent it was talking to
                       says where the work stands. When one hits its limit mid-task the task
                       moves to the next agent after 3 seconds (Esc
                       cancels). Tabs show ◐ out of quota, ✗ needs login.
  esc, shift+tab, arrows
                       keys that are not text go to the agent on screen, so
                       they do what they do in that CLI. When the agent asks
                       something (a permission, a menu) it gets all keys
                       until it is answered.
  ctrl+\\               type one message straight into the agent, for its
                       own menus and completion; then typing is alb's again
  @agent / @model      in front of a task: use that agent or model once
  /pin <agent>         send every task to one agent until /unpin
  /loop every 10m: <task>
                       run a task in the background on a timer, in an
                       agent's headless mode (/loops lists, /loop stop L1)
  /usage               how much of each subscription is used (also ctrl+u in
                       the empty prompt bar)
  alt+1-9              jump to an agent (or click its tab, or /tab <name>)
  shift+pgup / pgdn    scroll back and forward
  /quit                leave alb (also ctrl+c twice)
  /help                show the keys again

alb keeps one transcript and one state file for the project, copied from
the agents' own session logs, so an agent can pick up where another left
off: .alb/ inside a git repository, ~/.alb/projects/ elsewhere. When the
project has a CLAUDE.md, AGENTS.md or GEMINI.md, the missing names are
linked to it. Existing files are never changed.

Config is optional: ~/.alb/config.toml, or the file named by --config or
the ALB_CONFIG variable. `memory = false` there turns the shared memory off.
`claude_usage = false` stops alb reading Claude's usage through its status
line (the line under Claude's input box then goes away too).
`auto = false` sends typing to the agent on screen instead; alb then picks
only for what is typed after ctrl+\\ (tab there shows the next agent).
";

/// Whether the kitty keyboard flags were pushed and must be popped on exit.
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

fn main() -> Result<()> {
    let mut config_path = std::env::var_os("ALB_CONFIG").map(PathBuf::from);
    let mut args = std::env::args().skip(1);

    // Claude Code runs `alb __statusline <file>` as its status line command
    // in the sessions alb starts. It saves the usage figures and prints
    // them as that one line.
    if std::env::args().nth(1).as_deref() == Some("__statusline") {
        if let Some(file) = std::env::args().nth(2) {
            let mut input = String::new();
            if io::stdin().read_to_string(&mut input).is_ok() {
                let _ = host::save_status_usage(&input, Path::new(&file));
                // Dim, so it reads as a footnote under Claude's input box.
                println!("\x1b[2m{}\x1b[0m", host::status_line_text(&input));
            }
        }
        return Ok(());
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("alb {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--config" => config_path = Some(args.next().context("--config needs a file path")?.into()),
            other => bail!("unknown argument {other:?}\n\n{USAGE}"),
        }
    }
    let cfg = Config::load(config_path.as_deref())?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!("alb is an interactive app and has to be run in a terminal");
    }
    let cwd = std::env::current_dir().context("cannot read the current directory")?;

    let mut terminal = ratatui::init();
    // Both questions are answered through the keyboard channel, so they are
    // asked before the thread that reads keys exists.
    let colors = host::query_colors(Duration::from_secs(1));
    let enhanced = matches!(crossterm::terminal::supports_keyboard_enhancement(), Ok(true));

    let restore_previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        leave_host_modes();
        restore_previous(info);
    }));

    let result = enter_host_modes(cfg.mouse, enhanced).and_then(|()| run(&mut terminal, cfg, colors, cwd));
    leave_host_modes();
    ratatui::restore();
    result
}

/// Switches on the terminal features alb needs beyond raw mode.
fn enter_host_modes(mouse: bool, enhanced: bool) -> Result<()> {
    let mut out = io::stdout();
    // Save the window title so it can be put back on exit.
    out.write_all(b"\x1b[22;0t")?;
    execute!(out, EnableBracketedPaste, EnableFocusChange)?;
    if mouse {
        execute!(out, EnableMouseCapture)?;
    }
    if enhanced {
        // Lets alb tell shift+enter from enter and escape from alt.
        execute!(out, PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
        KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

/// Undoes `enter_host_modes`. Safe to call more than once and from a panic.
fn leave_host_modes() {
    let mut out = io::stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableMouseCapture, DisableFocusChange, DisableBracketedPaste);
    // Default cursor shape, then the saved window title.
    let _ = out.write_all(b"\x1b[0 q\x1b[23;0t");
    let _ = out.flush();
}

/// True when Claude Code already has a status line configured for this user
/// or this project. A settings file that cannot be read counts as "yes":
/// when in doubt, leave it alone.
fn user_has_status_line(home: &Path, cwd: &Path) -> bool {
    let files = [
        home.join(".claude").join("settings.json"),
        home.join(".claude").join("settings.local.json"),
        cwd.join(".claude").join("settings.json"),
        cwd.join(".claude").join("settings.local.json"),
    ];
    files.iter().any(|file| match std::fs::read_to_string(file) {
        Err(_) => false,
        Ok(text) => serde_json::from_str::<serde_json::Value>(&text).map_or(true, |v| !v["statusLine"].is_null()),
    })
}

/// Asks agy how much quota is left, now and every ten minutes. `agy usage`
/// is agy's own command; it sends no prompt and costs nothing.
fn watch_agy_usage(command: String, agent: String, tx: SyncSender<AppEvent>) {
    std::thread::spawn(move || {
        loop {
            let output = std::process::Command::new(&command)
                .args(["usage", "--json"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .output();
            if let Ok(output) = output {
                for signal in agy_usage(&String::from_utf8_lossy(&output.stdout), &agent) {
                    if tx.send(AppEvent::Signal(signal)).is_err() {
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_secs(600));
        }
    });
}

/// Sets up the shared memory for this project: links the memory file under
/// the names each agent reads, and starts copying the agents' session logs
/// into one transcript. Returns a line for the status bar when there is
/// something to tell.
fn start_memory_layer(
    home: &Path,
    workspace: Workspace,
    claude_usage: bool,
    tx: SyncSender<AppEvent>,
) -> (Option<Box<dyn SessionWatch>>, Option<String>) {
    if let Err(error) = workspace.prepare() {
        return (None, Some(format!("memory is off: cannot create {}: {error}", workspace.data_dir.display())));
    }
    // Links are only made in a project of its own, never in the home folder.
    let note = workspace.repo_root.as_deref().and_then(|root| {
        memory::apply_links(root, &memory::plan_links(root))
            .unwrap_or_else(|error| Some(format!("memory: could not link the memory file: {error}")))
    });
    // Claude Code hands its usage figures to a status line command. alb
    // offers itself as that command only when the user has none of their
    // own, so nothing they set up is replaced.
    let wanted = claude_usage && !user_has_status_line(home, &workspace.cwd);
    let usage_capture = match (wanted, std::env::current_exe()) {
        (true, Ok(helper)) => Some(UsageCapture { helper, file: home.join(".alb").join("claude-usage.json") }),
        _ => None,
    };
    let mirror = Mirror::start(
        MirrorPaths {
            data_dir: workspace.data_dir,
            project: workspace.cwd,
            claude_projects: home.join(".claude").join("projects"),
            codex_sessions: home.join(".codex").join("sessions"),
            usage_capture,
        },
        Duration::from_secs(1),
        // Limit, login and usage news the mirror reads from the agents' logs.
        move |signal| {
            let _ = tx.send(AppEvent::Signal(signal));
        },
    );
    (Some(Box::new(mirror)), note)
}

fn run(terminal: &mut DefaultTerminal, cfg: Config, colors: HostColors, cwd: PathBuf) -> Result<()> {
    // Bounded, so an agent printing faster than alb can draw is slowed down
    // instead of filling memory.
    let (tx, rx) = sync_channel::<AppEvent>(1024);
    let size = terminal.size()?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let workspace = home.as_deref().map(|home| Workspace::discover(&cwd, home));
    // Plans are kept with the project's other shared files.
    let plans_dir = workspace.as_ref().map_or_else(|| cwd.join(".alb"), |w| w.data_dir.clone()).join("plans");
    let repo_root = workspace.as_ref().and_then(|w| w.repo_root.clone());
    let state_file = home.as_ref().map(|home| home.join(".alb").join("state.json"));
    let (watch, note) = match (cfg.memory, home, workspace) {
        (true, Some(home), Some(workspace)) => start_memory_layer(&home, workspace, cfg.claude_usage, tx.clone()),
        (true, ..) => (None, Some("memory is off: no home folder is set".to_string())),
        (false, ..) => (None, None),
    };
    for agent in cfg.agents.iter().filter(|agent| agent.kind() == AgentKind::Agy) {
        watch_agy_usage(agent.command.clone(), agent.name.clone(), tx.clone());
    }
    let env = Env { colors, cwd, plans_dir, watch, repo_root, state_file };
    let mut app = App::new(cfg, size.width, size.height, env, tx.clone());
    if let Some(note) = note {
        app.announce(note);
    }

    std::thread::spawn(move || {
        while let Ok(event) = crossterm::event::read() {
            if tx.send(AppEvent::Term(event)).is_err() {
                break;
            }
        }
    });

    let mut out = io::stdout();
    let mut mouse_captured = app.mouse_enabled();
    let mut dirty = true;
    loop {
        if dirty && !app.holding_frame() {
            terminal.draw(|frame| app.draw(frame))?;
            dirty = false;
        }
        let for_host = app.take_host_output();
        if !for_host.is_empty() {
            out.write_all(&for_host)?;
            out.flush()?;
        }
        if let Some(text) = app.take_copied() {
            host::copy_to_system_clipboard(&text);
        }
        if app.mouse_enabled() != mouse_captured {
            mouse_captured = app.mouse_enabled();
            if mouse_captured {
                execute!(out, EnableMouseCapture)?;
            } else {
                execute!(out, DisableMouseCapture)?;
            }
        }
        if app.should_quit() {
            break;
        }

        let mut wait =
            app.next_deadline().map_or(Duration::from_secs(3600), |due| due.saturating_duration_since(Instant::now()));
        if dirty {
            // A frame is being held back; look again shortly.
            wait = wait.min(Duration::from_millis(10));
        }
        match rx.recv_timeout(wait) {
            Ok(event) => {
                app.handle(event);
                dirty = true;
                // Agents write in bursts. Take what has already arrived so
                // one burst costs one redraw, but never starve the screen.
                let burst_end = Instant::now() + Duration::from_millis(4);
                while Instant::now() < burst_end {
                    match rx.try_recv() {
                        Ok(event) => app.handle(event),
                        Err(_) => break,
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if app.tick(Instant::now()) {
            dirty = true;
        }
    }
    // Dropping the app hangs up on every agent.
    drop(app);
    Ok(())
}
