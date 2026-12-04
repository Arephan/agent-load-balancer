//! Runs the real `alb` program inside a pseudo-terminal and plays the part
//! of the terminal around it: answers the questions alb asks at start-up,
//! types keys the way a terminal with the kitty keyboard protocol sends
//! them (Ghostty, kitty, WezTerm), and checks what reaches the agent.
//!
//! The agent is a small script that records every byte it is given.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};

/// How the pretend terminal behaves.
#[derive(Clone, Copy)]
struct Terminal {
    /// Answers the kitty keyboard question, as Ghostty does.
    kitty_keyboard: bool,
    /// Background colour it reports, if it answers colour questions.
    background: Option<&'static str>,
}

struct Session {
    dir: PathBuf,
    child: Box<dyn Child + Send + Sync>,
    /// The keyboard side of the terminal, shared with the thread that answers alb's questions.
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    /// Everything alb has written to the terminal so far.
    output: Arc<Mutex<Vec<u8>>>,
    _reader_done: Receiver<()>,
}

fn unique_dir(label: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("alb-e2e-{label}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

impl Session {
    /// Starts alb with one agent that runs `script` under bash.
    fn start(label: &str, terminal: Terminal, script: &str) -> Session {
        let dir = unique_dir(label);
        let script = script.replace("$DIR", &dir.display().to_string());
        let agent = format!(
            "[[agent]]\nname = \"rec\"\ncommand = \"/bin/bash\"\nargs = [\"--norc\", \"-c\", {}]\n",
            toml_string(&script)
        );
        Session::start_in(dir, terminal, &agent)
    }

    /// Starts alb with one agent whose program is called `claude` and runs
    /// `script`, so alb treats it as Claude Code.
    fn start_as_claude(label: &str, terminal: Terminal, script: &str) -> Session {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_dir(label);
        let program = dir.join("claude");
        let script = script.replace("$DIR", &dir.display().to_string());
        std::fs::write(&program, format!("#!/bin/bash\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let agent =
            format!("[[agent]]\nname = \"claude\"\ncommand = {}\n", toml_string(&program.display().to_string()));
        Session::start_in(dir, terminal, &agent)
    }

    fn start_in(dir: PathBuf, terminal: Terminal, agent: &str) -> Session {
        let config = dir.join("config.toml");
        std::fs::write(&config, format!("memory = false\n\n{agent}")).unwrap();

        let pair =
            native_pty_system().openpty(PtySize { rows: 30, cols: 100, pixel_width: 0, pixel_height: 0 }).unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_alb"));
        cmd.cwd(&dir);
        // A home of its own, so nothing of the real user's is read or written.
        cmd.env("HOME", &dir);
        cmd.env("ALB_CONFIG", &config);
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(pair.master.take_writer().unwrap()));
        let answers = writer.clone();
        let output = Arc::new(Mutex::new(Vec::new()));
        let seen = output.clone();
        let (done_tx, done_rx) = mpsc::channel();

        // The terminal's side of the conversation: answer what a real one
        // answers. Questions arrive whole in practice; a carry-over handles
        // one that is split across two reads.
        std::thread::spawn(move || {
            let _keep_open = pair.master;
            let mut pending: Vec<u8> = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                seen.lock().unwrap().extend_from_slice(&buf[..n]);
                pending.extend_from_slice(&buf[..n]);
                let mut reply = Vec::new();
                loop {
                    let questions: [(&[u8], Option<Vec<u8>>); 4] = [
                        (b"\x1b]10;?\x1b\\", terminal.background.map(|_| b"\x1b]10;rgb:d0d0/d0d0/d0d0\x1b\\".to_vec())),
                        (b"\x1b]11;?\x1b\\", terminal.background.map(|bg| format!("\x1b]11;{bg}\x1b\\").into_bytes())),
                        (b"\x1b[?u", terminal.kitty_keyboard.then(|| b"\x1b[?0u".to_vec())),
                        (b"\x1b[c", Some(b"\x1b[?62;c".to_vec())),
                    ];
                    let first = questions
                        .iter()
                        .filter_map(|(q, a)| find(&pending, q).map(|at| (at, q.len(), a.clone())))
                        .min_by_key(|(at, ..)| *at);
                    let Some((at, len, answer)) = first else { break };
                    reply.extend(answer.unwrap_or_default());
                    pending.drain(..at + len);
                }
                if pending.len() > 64 {
                    let keep = pending.len() - 16;
                    pending.drain(..keep);
                }
                if !reply.is_empty() {
                    let mut keyboard = answers.lock().unwrap();
                    if keyboard.write_all(&reply).and_then(|()| keyboard.flush()).is_err() {
                        break;
                    }
                }
            }
            let _ = done_tx.send(());
        });

        Session { dir, child, writer, output, _reader_done: done_rx }
    }

    fn output(&self) -> Vec<u8> {
        self.output.lock().unwrap().clone()
    }

    /// Waits until alb has drawn `text` somewhere on the screen.
    fn wait_for_text(&self, text: &str) {
        self.wait(&format!("{text:?} on screen"), |s| find(&s.output(), text.as_bytes()).is_some());
    }

    fn wait(&self, what: &str, done: impl Fn(&Session) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; alb wrote:\n{}",
                String::from_utf8_lossy(&self.output()).escape_debug()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn type_keys(&mut self, bytes: &[u8]) {
        {
            let mut keyboard = self.writer.lock().unwrap();
            keyboard.write_all(bytes).unwrap();
            keyboard.flush().unwrap();
        }
        // A person does not type faster than the program reads.
        std::thread::sleep(Duration::from_millis(60));
    }

    fn file(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.dir.join(name)).unwrap_or_default()
    }

    /// Quits through the prompt bar and returns alb's exit code.
    fn quit(mut self, open_prompt: &[u8]) -> (u32, Vec<u8>, PathBuf) {
        self.type_keys(open_prompt);
        self.type_keys(b"/quit");
        self.type_keys(b"\r");
        let deadline = Instant::now() + Duration::from_secs(10);
        let code = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status.exit_code();
            }
            assert!(Instant::now() < deadline, "alb did not exit after /quit");
            std::thread::sleep(Duration::from_millis(20));
        };
        std::thread::sleep(Duration::from_millis(100));
        (code, self.output(), self.dir.clone())
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn toml_string(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

fn wait_for_file(path: &Path, expected: &[u8]) -> Vec<u8> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let got = std::fs::read(path).unwrap_or_default();
        if got == expected || Instant::now() >= deadline {
            return got;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Records every byte typed into the agent, unprocessed.
const RECORDER: &str = "stty raw -echo; printf 'READY'; exec cat > $DIR/got.bin";

const GHOSTTY: Terminal = Terminal { kitty_keyboard: true, background: Some("rgb:1e1e/1e1e/2e2e") };
const PLAIN: Terminal = Terminal { kitty_keyboard: false, background: None };

#[test]
fn keys_from_a_kitty_protocol_terminal_reach_the_agent_as_it_expects_them() {
    let mut s = Session::start("kitty", GHOSTTY, RECORDER);
    s.wait_for_text("READY");
    assert!(find(&s.output(), b"\x1b[>1u").is_some(), "alb turns the protocol on when the terminal has it");

    s.type_keys(b"hi"); //                 plain text
    s.type_keys(b"\x1b[13;2u"); //         shift+enter: new line, do not send
    s.type_keys(b"\r"); //                 enter
    s.type_keys(b"\x1b[27u"); //           escape, sent unambiguously
    s.type_keys(b"\x1b[97;5u"); //         ctrl+a
    s.type_keys(b"\x1b[98;3u"); //         alt+b
    s.type_keys(b"\x1b[9;2u"); //          shift+tab
    s.type_keys(b"\x1b[A"); //             up
    s.type_keys(b"\x1b[1;5C"); //          ctrl+right
    s.type_keys(b"\x1b[127;3u"); //        alt+backspace
    s.type_keys("한".as_bytes()); //        composed text from an input method

    let mut expected = b"hi\n\r\x1b\x01\x1bb\x1b[Z\x1b[A\x1b[1;5C\x1b\x7f".to_vec();
    expected.extend_from_slice("한".as_bytes());
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(
        String::from_utf8_lossy(&got).escape_debug().to_string(),
        String::from_utf8_lossy(&expected).escape_debug().to_string()
    );

    // ctrl+\ is alb's own key: it must not reach the agent
    let (code, output, dir) = s.quit(b"\x1b[92;5u");
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(dir.join("got.bin")).unwrap(), expected, "nothing typed in the prompt bar leaked");
    assert!(find(&output, b"\x1b[<1u").is_some(), "the protocol is switched back off on the way out");
    assert!(find(&output, b"\x1b[?1049l").is_some(), "and the normal screen is restored");
}

#[test]
fn a_terminal_without_the_kitty_protocol_still_works() {
    let mut s = Session::start("plain", PLAIN, RECORDER);
    s.wait_for_text("READY");
    assert!(find(&s.output(), b"\x1b[>1u").is_none(), "the protocol is not switched on blind");

    s.type_keys(b"ok");
    s.type_keys(b"\r");
    s.type_keys(b"\x01"); //   ctrl+a as a plain control byte
    s.type_keys(b"\x1b[Z"); // shift+tab
    let expected = b"ok\r\x01\x1b[Z".to_vec();
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(
        String::from_utf8_lossy(&got).escape_debug().to_string(),
        String::from_utf8_lossy(&expected).escape_debug().to_string()
    );

    // ctrl+\ arrives as the byte 0x1c here
    let (code, _, dir) = s.quit(b"\x1c");
    assert_eq!(code, 0);
    assert_eq!(std::fs::read(dir.join("got.bin")).unwrap(), expected);
}

#[test]
fn pasted_text_and_mouse_wheel_do_not_turn_into_stray_keys() {
    let mut s = Session::start("paste", GHOSTTY, RECORDER);
    s.wait_for_text("READY");
    assert!(find(&s.output(), b"\x1b[?2004h").is_some(), "alb asks the terminal to mark pastes");
    s.type_keys(b"\x1b[200~two\nlines\x1b[201~");
    // the agent did not ask for marked pastes, so it gets the text as typed lines
    let expected = b"two\rlines".to_vec();
    assert_eq!(wait_for_file(&s.dir.join("got.bin"), &expected), expected);

    // a wheel turn scrolls alb's history; the agent, which did not ask for the mouse, sees nothing
    s.type_keys(b"\x1b[<64;10;10M");
    s.type_keys(b"\x1b[<65;10;10M");
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(s.file("got.bin"), expected);
    let (code, ..) = s.quit(b"\x1b[92;5u");
    assert_eq!(code, 0);
}

#[test]
fn an_agent_asking_for_the_background_colour_gets_the_real_terminals_answer() {
    // agents use this to choose a light or a dark theme
    let ask = r#"stty raw -echo; printf '\033]11;?\007'; IFS= read -r -d '\\' reply; printf '%s' "$reply" > $DIR/bg.txt; printf 'ASKED'; exec cat > /dev/null"#;
    let s = Session::start("colour", GHOSTTY, ask);
    s.wait_for_text("ASKED");
    let answer = String::from_utf8_lossy(&s.file("bg.txt")).to_string();
    assert!(answer.contains("]11;rgb:1e1e/1e1e/2e2e"), "{:?}", answer.escape_debug().to_string());
    let (code, ..) = s.quit(b"\x1b[92;5u");
    assert_eq!(code, 0);
}

#[test]
fn the_screen_shows_the_tab_the_agent_and_both_bars() {
    // alb redraws only the cells that changed, so a phrase with spaces is
    // not one run of bytes; single words are.
    let s = Session::start("screen", GHOSTTY, "printf 'agent-says-hi'; exec cat");
    s.wait_for_text("agent-says-hi");
    s.wait_for_text("rec");
    s.wait_for_text("alb");
    s.wait_for_text("pick");
    let (code, ..) = s.quit(b"\x1b[92;5u");
    assert_eq!(code, 0);
}

#[test]
fn what_is_typed_goes_through_alb_and_reaches_the_agent_it_picks() {
    // a stand-in for Claude Code: notes how it was started, shows an input
    // box, and records every byte it is given
    let claude = "printf '%s' \"$*\" > $DIR/args.txt; stty raw -echo; printf '%s\\r\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; exec cat > $DIR/got.bin";
    let mut s = Session::start_as_claude("auto", GHOSTTY, claude);
    s.wait_for_text("❯");
    s.wait_for_text("picks");

    // no key is needed to get to alb: text waits in its bar until Enter
    s.type_keys(b"add a button");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(s.file("got.bin"), b"", "nothing reaches the agent while the message is being written");
    s.type_keys(b"\r");

    // building goes to sonnet: the agent is started on it and given the message
    let expected = b"add a button\r".to_vec();
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(&expected));
    assert_eq!(String::from_utf8_lossy(&s.file("args.txt")), "--model sonnet");

    // Esc is not text: it interrupts the agent as it would without alb
    s.type_keys(b"\x1b[27u");
    let expected = b"add a button\r\x1b".to_vec();
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(String::from_utf8_lossy(&got).escape_debug().to_string(), "add a button\\r\\u{1b}");

    let (code, ..) = s.quit(b"");
    assert_eq!(code, 0);
}

#[test]
fn a_slash_reaches_the_agent_at_once_and_the_up_arrow_brings_a_message_back() {
    // the stand-in for Claude Code again; it adds to its record when alb
    // starts it a second time on another model
    let claude = "stty raw -echo; printf '%s\\r\\n' '──────────────────────────────' '❯ ' '──────────────────────────────'; exec cat >> $DIR/got.bin";
    let mut s = Session::start_as_claude("slash", GHOSTTY, claude);
    s.wait_for_text("❯");
    s.wait_for_text("picks");

    // a slash begins one of the CLI's own commands, so the keys go to it
    // as they are typed and its own menu can list what there is
    s.type_keys(b"/co");
    let mut expected = b"/co".to_vec();
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(&expected));

    // Esc takes the half-typed command back out of the agent's input box.
    // The Esc itself stays with alb: the agent would take it for "stop".
    s.type_keys(b"\x1b[27u");
    expected.extend_from_slice(b"\x7f\x7f\x7f");
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(
        String::from_utf8_lossy(&got).escape_debug().to_string(),
        String::from_utf8_lossy(&expected).escape_debug().to_string()
    );

    s.type_keys(b"add a button");
    s.type_keys(b"\r");
    expected.extend_from_slice(b"add a button\r");
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(
        String::from_utf8_lossy(&got).escape_debug().to_string(),
        String::from_utf8_lossy(&expected).escape_debug().to_string()
    );

    // the up arrow is alb's: it puts the message back in the bar, and
    // Enter sends it again. The agent never sees the arrow.
    s.type_keys(b"\x1b[A");
    s.type_keys(b"\r");
    expected.extend_from_slice(b"add a button\r");
    let got = wait_for_file(&s.dir.join("got.bin"), &expected);
    assert_eq!(
        String::from_utf8_lossy(&got).escape_debug().to_string(),
        String::from_utf8_lossy(&expected).escape_debug().to_string()
    );

    let (code, ..) = s.quit(b"");
    assert_eq!(code, 0);
}

#[test]
fn shift_and_an_arrow_shows_the_next_tab() {
    let dir = unique_dir("tabs");
    let agent = |name: &str, says: &str| {
        format!(
            "[[agent]]\nname = \"{name}\"\ncommand = \"/bin/bash\"\nargs = [\"--norc\", \"-c\", {}]\n",
            toml_string(&format!("printf '{says}'; exec cat"))
        )
    };
    let agents = format!("{}\n{}", agent("one", "FIRST-TAB"), agent("two", "SECOND-TAB"));
    let mut s = Session::start_in(dir, PLAIN, &agents);
    s.wait_for_text("FIRST-TAB");
    assert!(find(&s.output(), b"SECOND-TAB").is_none(), "an agent starts when its tab is first shown");

    // shift+right, as terminals send it with and without the kitty
    // protocol. It needs no setting, which alt with a digit does on a Mac.
    s.type_keys(b"\x1b[1;2C");
    s.wait_for_text("SECOND-TAB");
    let (code, ..) = s.quit(b"\x1c");
    assert_eq!(code, 0);
}

#[test]
fn the_status_line_helper_prints_usage_and_saves_it() {
    // what Claude Code runs as its status line in a session alb started
    use std::process::{Command, Stdio};
    let dir = unique_dir("statusline");
    let file = dir.join("usage.json");
    let mut helper = Command::new(env!("CARGO_BIN_EXE_alb"))
        .arg("__statusline")
        .arg(&file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input =
        r#"{"cwd":"/private/project","rate_limits":{"seven_day":{"used_percentage":57,"resets_at":1900000000}}}"#;
    helper.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = helper.wait_with_output().unwrap();
    assert!(output.status.success());
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("usage · week 57%"), "{shown:?}");
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("seven_day") && !saved.contains("/private/project"), "{saved}");
}
