//! One program running in its own pseudo-terminal.
//!
//! The program is started exactly as the user would start it in a shell:
//! same user, same working directory, same environment apart from the
//! variables that name the terminal. alb never touches the program's login.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use anyhow::{Context, Result};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

/// What to run.
#[derive(Clone, Debug, Default)]
pub struct SpawnSpec {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PaneEvent {
    /// Bytes the program wrote to its terminal.
    Output(Vec<u8>),
    /// The program ended. Output still in the pipe can arrive after this.
    Exited { code: u32 },
}

pub struct Pane {
    master: Box<dyn MasterPty + Send>,
    input: mpsc::Sender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    pid: Option<u32>,
}

/// Variables that tell a program which terminal it is in. The program is in
/// alb's terminal now, so the outer terminal's values would be wrong: a CLI
/// that sees "ghostty" turns on features alb's screen model does not have.
const HOST_TERMINAL_VARS: [&str; 26] = [
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "ITERM_SESSION_ID",
    "ITERM_PROFILE",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "KITTY_INSTALLATION_DIR",
    "KITTY_LISTEN_ON",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "WEZTERM_EXECUTABLE",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "ALACRITTY_SOCKET",
    "ALACRITTY_LOG",
    "WT_SESSION",
    "VTE_VERSION",
    "KONSOLE_VERSION",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "ZELLIJ",
];

impl Pane {
    /// Starts the program. `on_event` is called from background threads.
    pub fn spawn(
        spec: &SpawnSpec,
        rows: u16,
        cols: u16,
        on_event: impl Fn(PaneEvent) + Send + Clone + 'static,
    ) -> Result<Pane> {
        let pair = native_pty_system().openpty(pty_size(rows, cols)).context("cannot open a pseudo-terminal")?;

        let mut cmd = CommandBuilder::new(&spec.command);
        cmd.args(&spec.args);
        // portable-pty starts in the home directory unless told otherwise.
        match &spec.cwd {
            Some(dir) => cmd.cwd(dir),
            None => cmd.cwd(std::env::current_dir().context("cannot read the current directory")?),
        }
        for var in HOST_TERMINAL_VARS {
            cmd.env_remove(var);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "alb");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        for (key, value) in &spec.env {
            cmd.env(key, value);
        }

        let mut child = pair.slave.spawn_command(cmd).with_context(|| format!("cannot start `{}`", spec.command))?;
        // Only the program may hold the other end, or its exit is never seen.
        drop(pair.slave);

        let pid = child.process_id();
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().context("cannot read from the pseudo-terminal")?;
        let mut writer = pair.master.take_writer().context("cannot write to the pseudo-terminal")?;

        let emit = on_event.clone();
        thread::spawn(move || {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => emit(PaneEvent::Output(buf[..n].to_vec())),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });

        // Writes go through a thread so a program that is slow to read its
        // input can never stall the interface.
        let (input, queued) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            for bytes in queued {
                if writer.write_all(&bytes).and_then(|()| writer.flush()).is_err() {
                    break;
                }
            }
        });

        thread::spawn(move || {
            let code = child.wait().map_or(1, |status| status.exit_code());
            on_event(PaneEvent::Exited { code });
        });

        Ok(Pane { master: pair.master, input, killer, pid })
    }

    /// Queues bytes for the program's keyboard input. Never blocks.
    pub fn write(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            // A send error means the program is gone; nothing to do.
            let _ = self.input.send(bytes);
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        self.master.resize(pty_size(rows, cols)).context("cannot resize the pseudo-terminal")
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Wakes a program that stopped itself. A CLI that handles ctrl+z by
    /// suspending has no shell here to bring it back, so alb does it.
    pub fn resume(&self) {
        let own_group = self.pid.and_then(|pid| libc::pid_t::try_from(pid).ok());
        let foreground = self.master.process_group_leader();
        for group in [own_group, foreground.filter(|g| Some(*g) != own_group)].into_iter().flatten() {
            if group > 1 {
                // SAFETY: kill only sends a signal; a negative pid addresses
                // the process group the program was started in.
                unsafe {
                    libc::kill(-group, libc::SIGCONT);
                }
            }
        }
    }

    pub fn kill(&mut self) {
        // Asks politely (hangup) first, then forces it.
        let _ = self.killer.kill();
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.kill();
    }
}

fn pty_size(rows: u16, cols: u16) -> PtySize {
    PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn sh(script: &str) -> SpawnSpec {
        SpawnSpec { command: "/bin/sh".into(), args: vec!["-c".into(), script.into()], ..SpawnSpec::default() }
    }

    fn start(spec: &SpawnSpec, rows: u16, cols: u16) -> (Pane, mpsc::Receiver<PaneEvent>) {
        let (tx, rx) = mpsc::channel();
        let pane = Pane::spawn(spec, rows, cols, move |ev| {
            let _ = tx.send(ev);
        })
        .unwrap();
        (pane, rx)
    }

    /// Collects output until `done` says the text so far is enough.
    fn read_until(rx: &mpsc::Receiver<PaneEvent>, done: impl Fn(&str, Option<u32>) -> bool) -> (String, Option<u32>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut text = String::new();
        let mut code = None;
        while !done(&text, code) {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(PaneEvent::Output(bytes)) => text.push_str(&String::from_utf8_lossy(&bytes)),
                Ok(PaneEvent::Exited { code: c }) => code = Some(c),
                Err(_) => panic!("timed out; output so far: {text:?}, exit: {code:?}"),
            }
        }
        (text, code)
    }

    #[test]
    fn program_output_and_exit_code_are_reported() {
        let (_pane, rx) = start(&sh("printf hello-from-pty; exit 3"), 24, 80);
        let (text, code) = read_until(&rx, |t, c| t.contains("hello-from-pty") && c.is_some());
        assert!(text.contains("hello-from-pty"));
        assert_eq!(code, Some(3));
    }

    #[test]
    fn written_bytes_reach_the_program_as_keyboard_input() {
        let (pane, rx) = start(&sh("read line; echo \"got:$line\""), 24, 80);
        pane.write(b"ping\r".to_vec());
        let (text, _) = read_until(&rx, |t, _| t.contains("got:ping"));
        assert!(text.contains("got:ping"));
    }

    #[test]
    fn program_sees_the_pane_size_and_later_resizes() {
        let (pane, rx) = start(&sh("stty size; read go; stty size"), 30, 100);
        read_until(&rx, |t, _| t.contains("30 100"));
        pane.resize(40, 120).unwrap();
        pane.write(b"\r".to_vec());
        read_until(&rx, |t, _| t.contains("40 120"));
    }

    #[test]
    fn program_is_told_it_runs_in_alb_not_in_the_outer_terminal() {
        let (_pane, rx) =
            start(&sh("echo \"$TERM|$TERM_PROGRAM|$COLORTERM|${TMUX:-none}|${GHOSTTY_RESOURCES_DIR:-none}\""), 24, 80);
        let (text, _) = read_until(&rx, |t, _| t.contains('\n'));
        assert!(text.contains("xterm-256color|alb|truecolor|none|none"), "{text:?}");
    }

    #[test]
    fn extra_environment_and_working_directory_are_applied() {
        let mut spec = sh("echo \"$ALB_TEST_VAR in $(pwd -P)\"");
        spec.env.insert("ALB_TEST_VAR".into(), "set".into());
        spec.cwd = Some(PathBuf::from("/usr"));
        let (_pane, rx) = start(&spec, 24, 80);
        let (text, _) = read_until(&rx, |t, _| t.contains('\n'));
        assert!(text.contains("set in /usr"), "{text:?}");
    }

    #[test]
    fn missing_program_is_an_error_that_names_it() {
        let spec = SpawnSpec { command: "alb-no-such-program".into(), ..SpawnSpec::default() };
        let err = Pane::spawn(&spec, 24, 80, |_| {}).err().expect("spawn should fail");
        assert!(format!("{err:#}").contains("alb-no-such-program"), "{err:#}");
    }

    #[test]
    fn kill_ends_a_program_that_would_run_forever() {
        let (mut pane, rx) = start(&sh("echo ready; sleep 600"), 24, 80);
        read_until(&rx, |t, _| t.contains("ready"));
        pane.kill();
        let (_, code) = read_until(&rx, |_, c| c.is_some());
        assert!(code.is_some());
    }

    #[test]
    fn resume_wakes_a_program_that_suspended_itself() {
        // What a CLI does on ctrl+z: stop itself and wait for a shell's "fg".
        let (pane, rx) = start(&sh("echo before; kill -STOP $$; echo after"), 24, 80);
        read_until(&rx, |t, _| t.contains("before"));
        std::thread::sleep(Duration::from_millis(300));
        pane.resume();
        read_until(&rx, |t, _| t.contains("after"));
    }
}
