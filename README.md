# alb (Agent Load Balancer)

I pay for Claude, ChatGPT and Google's AI plan, and I kept running out of quota on one while the others sat idle. Switching by hand means explaining the whole task again to the next tool, and picking a model for every message gets old fast.

alb is a terminal app that runs the real `claude`, `codex` and `agy` programs as tabs and decides which one gets each message. You type in one prompt bar and alb picks the agent and model. The status line tells you who got it and why. If that agent hits its limit, the task moves to another one.

![alb sending a small task to codex because it has more quota left](docs/screenshots/routing.png)

That's Codex running inside alb. The bottom line says why it got the task: Claude was at 87% for the week.

![a finished plan waiting for Enter](docs/screenshots/plan.png)

A plan is saved to a file and waits. Nothing is built until you say so.

![the usage panel](docs/screenshots/usage.png)

## It only runs the official CLIs

The easy way to build this is a proxy that borrows your subscription login and calls the models directly. A few projects do that. I looked at them and backed off, because I don't want my accounts flagged over a convenience tool.

So alb starts each vendor's own program in a pseudo-terminal, under your login, the same way your shell would. Saved login tokens are never read. Quota numbers come from what the CLIs print or write to their own logs (`src/quota.rs` lists every source).

When a tool asks you to trust a folder, log in or update, you get the keyboard and alb waits.

## What it does

Every message is routed. There are three kinds of task (planning, building, routine) and each has its own list of agents and models to try. A new task goes to whichever subscription has the most quota left. Follow-ups stay with the agent that already has the context. After 15 quiet minutes the next message counts as a new task.

A planning task is written to a file, and nothing gets built until you press Enter or type something like "approved". Esc drops it.

When an agent runs out mid-task, alb takes a git snapshot under `refs/alb/checkpoints/`, waits 3 seconds (Esc cancels) and gives the task to the next agent with a note on where things stand. The next agent can catch up because alb keeps one transcript and one state file per project in `.alb/`, built from the agents' own session logs.

Smaller things:

- the tab bar shows how much of each subscription is used, `/usage` has the detail
- if the project has a `CLAUDE.md`, `AGENTS.md` or `GEMINI.md`, the missing names get linked to it (existing files are left alone)
- `/loop every 10m: run the tests and fix what fails` runs a task on a timer in an agent's headless mode

## Install

You need Rust (from rustup, a recent stable) and at least one of the CLIs installed and logged in: [Claude Code](https://claude.com/claude-code), [Codex](https://github.com/openai/codex) or Antigravity's `agy`.

```sh
cargo install --git https://github.com/Arephan/agent-load-balancer
```

Then run `alb` inside a project.

I've only used it on macOS so far. Linux should work, since nothing in it is Mac-only except how it reads the terminal's colours, but I haven't tried it there.

## Keys

| | |
|---|---|
| type, Enter | alb picks the agent and model |
| `@codex fix the flaky test` | send one task to a named agent or model (`@fable`, `@sonnet`, `@haiku`, `@neon`...) |
| `/pin codex`, `/unpin` | stick to one agent |
| `ctrl+\` | type one message straight into the agent on screen |
| esc, shift+tab, arrows | go to the agent on screen, as they would in that CLI |
| `alt+1` to `alt+9` | jump to a tab (or click it) |
| `shift+pgup`, `shift+pgdn` | scroll |
| `/usage`, `/loops`, `/help` | panels |
| `/quit` or ctrl+c twice | leave |

`alb --help` has the full list.

## Config

Optional, in `~/.alb/config.toml` (or `--config <file>`, or `ALB_CONFIG`).

```toml
auto = true          # false: typing goes to the agent on screen, alb only routes after ctrl+\
memory = true        # false: no shared transcript, state file or memory links
claude_usage = true  # false: don't read Claude's usage through its status line
```

Routes, the keyword lists behind the task types and the agents themselves can be changed there too. `src/config.rs` has the defaults.

## Where it stands

It's a few days old and I use it for my own work, so expect rough edges. Not built yet: a model-based task classifier (it's keyword rules for now), a transcript for agy, and split panes.

`docs/DESIGN.md` is the design journal. It's long, and it includes the things I got wrong first. `docs/research/` has notes on each CLI's session files and where quota figures can be read without touching a login.

## Working on it

```sh
cargo test
cargo clippy --all-targets
cargo fmt
```

Tests come before the code they cover. `tests/real_terminal.rs` runs the built binary in a pseudo-terminal, so anything about keys, start-up or shutdown goes there.

Patches that read a vendor's saved login or talk to a private API won't be merged.

## License

MIT
