# Agent Load Balancer (alb)

Rust TUI that load-balances the official claude/codex/agy CLIs. Read docs/DESIGN.md and docs/USER_FLOWS.md first. Never add anything that touches vendor OAuth tokens or private APIs.

## Working here
- Rust comes from rustup in `~/.cargo/bin`, which is not on PATH (Homebrew's old Rust is). Use
  `PATH="$HOME/.cargo/bin:$PATH" cargo test` and `cargo build --release`.
- Tests are written before the code they cover. `cargo test`, `cargo clippy --all-targets` and `cargo fmt` must be clean.
- Progress and decisions go in the Log at the end of `docs/DESIGN.md`. Research is in `docs/research/`.
- When driving alb or a vendor CLI from a script (tmux `send-keys`), capture and read the screen before every key
  press. The CLIs open on questions (trust this folder, update now) whose default answer is not always safe.
- Never answer a trust, login or update question for the user. Test from a folder that is already trusted.
- alb keeps this project's shared transcript and state in `.alb/` (ignored by git). `.alb/state.md` says where the
  work stands; notes written below its marker line are kept.
- Typing goes to alb's prompt bar by default (`auto`), so every message is routed. alb types into an agent only when
  `ready.rs` sees its input box and nothing that takes the keys away from it. A new kind of question a CLI can show
  is a new test there, with the screen as it was seen. Before it presses Enter alb checks that the box still shows
  what it pasted (`shows_message`); a new way a CLI draws a typed message is a test there too. After Enter it
  looks once more and presses Enter again only when the message still stands in a box drawn as a box
  (`still_shows_message`): a CLI that has just started can drop the key.
- A message that begins with `/` or `!` belongs to the CLI (a command of its own, a line for its shell). It is sent
  as typed: never routed, never with a note from alb, and a limit that follows it hands nothing over.
- Never type `/model` into Claude Code for the user: it rewrites their saved default model. A model is changed by
  restarting on the same session (`--resume <id> --model <x>`), which `App::launch` does.
- Anything that happens on a timer must be reachable from `App::next_deadline`: the real main loop sleeps until then.
  Tests that pump the clock themselves will not catch a missing wake-up; add a `next_deadline` test for it.
- Quota facts come only from what the CLIs write or print themselves (`src/quota.rs` lists the sources). Never read a
  CLI's saved login, and never change the user's settings files to get them.
- `tests/real_terminal.rs` runs the built `alb` in a pseudo-terminal and acts as the terminal around it. Anything
  about keys, start-up or shutdown belongs there. It looks for single words on screen: alb redraws only the cells
  that changed, so a phrase with spaces is never one run of bytes.
- The repository is public: `github.com/Arephan/agent-load-balancer`. Nothing personal goes into a commit: no real
  names, home folder paths, account details or text copied from someone's sessions. Examples use made-up values.
