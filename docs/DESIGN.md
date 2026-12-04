# Agent Load Balancer (ALB): Design Journal

> Codename: **Agent Load Balancer** · CLI binary: `alb` · Language: **Rust**
> Status: **Stages 1 to 4 built and tested, and from Stage 5 the usage dashboard and background loops. Not built: model-based classifier, agy transcript, log-in key, split panes** (started 2026-12-02)

## 1. The problem (in the author's words, distilled)
- Keeps running out of credits on one AI subscription while others sit idle.
- Has many subscriptions: **Claude Max 20x**, **ChatGPT (Codex)**, **Google AI Pro (Antigravity / `agy`, Gemini CLI)**, plus some free tiers.
- Wants **one interactive terminal app** (like Claude Code / agy, not a one-shot command) that
  **auto load-balances** across all subscriptions so he never has to pick a model.
- Wants it to be **sellable** → must be **100% ban-safe** for every user.

## 2. Hard requirements
1. **Interactive TUI**, feels like being *inside* Claude Code ("iframe" the real CLI into the terminal).
2. **Zero ban risk**: never extract/reuse OAuth tokens, never call private subscription APIs,
   never spoof official clients. Only run the **official vendor CLIs** as the user, with the user's own login.
3. **Auto model routing** by task type: no manual model choice (reduce cognitive load).
4. **Quota-aware balancing**: use subscriptions efficiently, fail over on limits.
5. **Context continuity**: switching Claude → Codex must not lose the conversation/work.
6. User logs into each CLI once; re-login occasionally is acceptable.

## 3. Model preferences (defaults for the router)
| Task type | Preferred | Fallbacks |
|---|---|---|
| Planning / architecture | **Claude Fable 5.2** (`claude --model fable`) or **Gemini 4 Neon** (`agy`) | GPT/Codex top model |
| Building / implementing | **Claude** (Sonnet) | Codex → Neon |
| Routine tasks | **Haiku** | Gemini Hydrogen/Flash → Codex mini |
| Job loops (background) | **Sonnet** (headless `claude -p`) | Codex `exec` → Gemini |

Notes: Fable = Anthropic flagship (1M ctx, expensive → burns quota fast).
Neon = Google Gemini 4 mid/frontier coding model (Carbon = deep planning, Hydrogen = fast).

## 4. Architecture
```
 user ─► ALB TUI (ratatui) ─► Router ─► Pane manager ─► PTY: claude / codex / agy (official CLIs)
                 │              │             │
                 │              │             └─ vt100 screen parse → limit/login detection
                 │              └─ classify task × quota left × cost weight → pick provider+model
                 └─ Memory layer: shared memory file, .alb/state.md, transcript, git checkpoints
```
### 4.1 "Iframe" = PTY embedding
Spawn the real CLIs in pseudo-terminals, render their screens in panes, forward keystrokes.
Each vendor sees normal usage of its own tool → ban-safe and sellable.

### 4.2 Routing
- Classifier: keyword rules first, then a cheap model (Haiku via `claude -p` / Gemini fast model).
- Score = `fit × quota_remaining × 1/cost_weight`. Sticky per task (no per-message hopping).
- Same-vendor model switches are preferred because they keep the full context. *As built:* not by typing `/model`
  (it rewrites the user's saved default), but by restarting the CLI on the same session with a model flag. See Log, Stage 3.
- Cross-vendor switches only at natural boundaries (plan done, task done, tests green) or at limit.
- Override: `@fable`, `@codex`, `@neon` prefix. Status bar always shows *what & why*.

### 4.3 Context continuity (ban-safe)
1. Prefer intra-vendor model switching (no context loss).
2. One canonical memory file symlinked as `CLAUDE.md` / `AGENTS.md` / `GEMINI.md`.
3. `.alb/state.md`: goal, decisions, done, in-progress, next, gotchas: kept fresh via instructions + Claude Code hooks (Stop, PreCompact).
4. `.alb/transcript.md`: full mirrored history from local session logs; new agent reads on demand.
   *As built (see Log, Stage 2):* alb writes both files itself from the CLIs' session logs. `state.md` has a part alb
   rebuilds (latest request, last reply, earlier requests, files changed, commands run) and a notes part that agents
   and people own. No instructions in memory files and no hooks are needed for it to stay fresh.
5. **Session translation** (best case): convert Claude session JSONL → Codex/Gemini native session format → `codex resume`. Real conversation carries over.
6. Git auto-checkpoint before every handoff.

### 4.4 Quota tracking
Local session logs (token counts per model), Claude Code statusline/hooks data, on-screen limit messages
("limit reached · resets 3pm"), cooldown state in `~/.alb/state.json`.

## 5. Buy vs build
**Use (Rust crates):** `portable-pty`, `vt100` or `alacritty_terminal`, `tui-term`, `ratatui` + `crossterm`,
`tokio`, `notify`, `gix`/`git2`, `serde` + `toml`.
**Prototype shortcut:** Zellij plugin (Rust/WASM): free panes/PTYs; but product ships standalone binary.
**Checked 2026-12-02 (details in `docs/research/tools-and-quota.md`):**
- Read for file formats only, local files, no tokens: `baton` (Rust, Apache-2.0, closest to our stack), `session-migrate`,
  `cli-continues`, `authsec-bridge`, `ccusage` (now covers Claude, Codex, Gemini and Antigravity from local logs).
- Same approach we want for quota: `ai-usage-cli` (runs `claude -p /usage`, reads Codex rollout files).
- Avoid, they read the CLIs' saved login tokens: `tandem`'s rate-limit poller, `fuelcheck-cli`, CodexBar.
- Not relevant: CC Switch (swaps API provider config), `which-ai-to-use`. Moonfold does not exist.
**Rejected (ban risk):** CLIProxyAPI, claude-code-router w/ subscription OAuth, OpenCode with Claude Max login.

**Build ourselves:** TUI shell, router + scoring, handoff engine, limit detectors, quota tracker.

## 6. Roadmap
1. PTY host: panes for claude/codex/agy, passthrough input, status bar. **Done 2026-12-02.**
2. Memory layer: canonical memory file, state.md, transcript mirror. **Done 2026-12-02.**
3. Router v1: rules + routing table, launch with right model. **Done 2026-12-02.**
4. Quota tracker + cross-vendor handoff + git checkpoints. **Done 2026-12-02** (handoff by prompt, not session translation).
5. Classifier, background job loops, split panes, dashboard. **Dashboard and loops done 2026-12-02; the rest open.**

## 7. UX decisions (locked)
Hybrid input · automatic handoff · full-screen + tabs · re-score at every task boundary · plans always need approval.
Details in `USER_FLOWS.md` §Decisions.

## 8. Log
- 2026-12-02: Concept, constraints, architecture, stack (Rust), model prefs captured. User flows drafted.
- 2026-12-02: UX decisions locked (see §7). Starting Stage 1 scaffold.
- 2026-12-02: HANDOFF.md written for next agent session (Claude Code). Rust toolchain upgrade still pending.
- 2026-12-02 (Claude Code session): **Toolchain.** rustup was already installed in `~/.cargo/bin` but is not on PATH,
  so Homebrew's Rust 1.70 answered first. Stable updated to 1.100.1. Build and test with
  `PATH="$HOME/.cargo/bin:$PATH" cargo test`. Nothing was installed or removed in Homebrew for this.
- 2026-12-02: **Stage 1 built.** `alb` starts the real `claude`, `codex` and `agy` in pseudo-terminals and shows them as
  tabs with a prompt bar and a status line. 132 automated tests (key encoding, prompt bar, config, terminal emulation,
  PTY, drawing, and the app driven against real PTYs). Checked by hand inside tmux against claude 2.1.334, codex 0.173.0
  and agy 1.5.22: all three start and draw correctly, typing (Korean included), resize, tab switching, quit. One
  one-word question was sent through claude (twice, once typed and once from the prompt bar) and through codex; both
  answered. agy was only looked at. `~/.local/bin/alb` links to `target/release/alb`.
- 2026-12-02: **Stage 1 decisions.**
  - Screen model is `vt100` 0.18.1 with our own ratatui widget. `tui-term` was dropped: it pins `vt100` 0.16, and our own
    widget lets the real terminal cursor follow the agent's cursor (needed for Korean input) and lets us draw a
    selection. `vt100` has been faithful enough for all three CLIs so far, so `alacritty_terminal` is not needed yet.
    Known losses: strikethrough text and clickable hyperlinks (OSC 8) are not modelled.
  - No `tokio` yet. One thread per pane for reading, writing and waiting, plus one bounded channel into the main loop.
  - alb answers what a terminal is asked at start-up: cursor position, device attributes, terminal name ("alb"), mode
    queries, and the text and background colours of the outer terminal so agents pick the right theme. Codex waits for
    the cursor position answer, so this is required, not polish.
  - Agents are told the truth about their terminal: `TERM=xterm-256color`, `TERM_PROGRAM=alb`, and the outer terminal's
    own variables (Ghostty, iTerm, kitty, tmux and so on) are removed for the child only.
  - Keys: agents get classic key bytes. alb asks the outer terminal for the kitty keyboard protocol only so it can tell
    shift+enter from enter (sent to the agent as a line feed, which all three treat as "new line").
  - alb's own keys: `ctrl+\` moves typing between the agent and the prompt bar; in the prompt bar `tab` shows the next
    agent; `alt+1-9` jumps to an agent; a click on a tab works too; `shift+pgup/pgdn` scrolls. Function keys are left to
    the agents because codex uses F2.
  - Prompt bar in Stage 1 types the task into the agent on screen, or into `@agent`. It never types into an agent that
    was not already running: the agent is started and shown, the text stays in the bar, and a second Enter sends it.
    `/pin`, `/unpin`, `/loop`, `@fable` and `@neon` are recognised and held back until their stage exists, so they are
    never passed to an agent by accident (claude has its own `/loop`).
  - Only the first agent starts at launch; the others start the first time their tab is shown.
  - Mouse is captured by default: the wheel scrolls, a drag selects and copies (system clipboard plus OSC 52). A program
    that reads the mouse itself gets the events instead. `/mouse off` hands the mouse back to the terminal.
  - `ctrl+z` is passed on and the agent is woken again shortly after, because there is no shell in the pane to `fg` it.
  - `ALB_TRACE_DIR=<dir>` writes every byte an agent prints to `<dir>/<agent>.raw`, for drawing bugs.
- 2026-12-02: **Stage 1 findings that shape the router.**
  - Claude Code 2.1.334 runs full screen with its own mouse handling and its own transcript scrolling. alb keeps no
    history for it; `shift+pgup` is passed on as PgUp. Codex and agy draw inline, so alb's history and selection apply.
  - Every CLI can open on a question instead of its input box. Seen today: claude "trust this folder?" (default **No,
    exit**), claude "Autocompact now defaults to 400k" notice, codex "trust this folder?", codex "Update available"
    (default **Update now**), agy "trust this folder?" (default Yes), agy announcement banner. The router must confirm the
    input box is on screen before it types anything.
  - That rule was learned the hard way: during testing an Enter meant for codex's input box landed on its update
    question and ran `brew upgrade --cask codex`, taking codex from 0.172.0 to 0.173.0. It finished cleanly. No other
    package was touched.
  - No trust question was answered on the user's behalf. This repo is still untrusted in all three CLIs; the first real run
    here will ask.
  - agy is signed in on Google AI Pro and was set to "Claude Opus 5.5 (Medium)". It offers Claude and GPT model groups as
    well as Gemini, each with a weekly and a five-hour limit. Its Gemini 4 names are Carbon, Argon, Neon and Hydrogen.
    The routing table in section 3 should be revisited with that in mind.
- 2026-12-02: **Research spike done** (`docs/research/session-formats.md`, `docs/research/tools-and-quota.md`).
  - Quota without touching tokens: Claude Code passes `rate_limits` (5-hour and 7-day percentage and reset time) to a
    status line command, and fires a `StopFailure` hook with `error: rate_limit` or `authentication_failed`. Codex writes
    `rate_limits` (used percent, window, reset) into every rollout file. `agy usage --json` exists as a subcommand (not
    run). Gemini CLI only shows quota inside `/stats model`.
  - Limit and login-expired strings for all four CLIs are listed in both research files.
  - Session translation: real converters exist and all of them report breakage when the CLIs change formats. Thinking
    blocks cannot cross vendors and tool names differ. Recommendation: default to a fresh session plus a handoff prompt
    built from a neutral transcript; write native session files only for Claude and Codex, and only as an extra.
- 2026-12-02: **Not verified.** The kitty keyboard path (shift+enter, escape) can only be exercised in a real Ghostty or
  kitty window, not in tmux, so it has unit tests but no live check. Nothing has been committed to git.
- 2026-12-02: **Two corrections from the research agents' final reports.** (1) The limit text quoted in section 4.4 and
  in USER_FLOWS Flow 4 ("5-hour limit reached") is no longer what Claude Code prints. Current text is
  "You've hit your session limit · resets 3:45pm" (also "weekly limit", "Opus limit", "Sonnet limit"). The Stage 4
  detector must match the current strings and prefer the `StopFailure` hook over screen text. (2) `claude --help` does
  not list `haiku` as a model alias, but `claude --model haiku` was used in today's live test and started Haiku 5.5.
- 2026-12-02: **Stage 2 built (memory layer).** 190 automated tests. Checked live from the home folder: one one-word
  question each through claude and codex inside alb, and both showed up in one `transcript.md` with `state.md`
  following the newest request. Checked in this repository too: nothing existing was changed.
  - **Where it lives.** Inside a git repository: `<repo>/.alb/`, with a `.gitignore` of `*` so a transcript is never
    committed by accident. Anywhere else, including the home folder: `~/.alb/projects/<folder name>/`, so stray folders
    get no new files. The home folder is never treated as a repository.
  - **Memory links (author, 2026-12-02: "leave alone").** A name that already exists is never touched, whether it is a
    file, a link or a broken link. When a project has at least one real memory file, the names that are missing are
    linked to it, preferring `AGENTS.md`, then `CLAUDE.md`, then `.claude/CLAUDE.md`, then `GEMINI.md`. A project with
    no memory file gets none: alb does not write one. No links are made outside a git repository.
  - **Transcript.** A background thread follows the CLIs' own session logs once a second and appends to
    `transcript.md`: what the user typed, what the agent said, and a one-line summary of each tool call. What tools
    printed is left out, because it is large and can hold secrets. Thinking is left out.
  - **Finding the right log.** Claude Code is started with `--session-id <uuid>`, an official flag, so its log file is
    known exactly and other Claude sessions in the same folder cannot be mixed in. The flag is not added when the
    user's own arguments already choose a session (`--resume`, `--continue`, `-p` and so on). Codex has no such flag,
    so its log is the rollout file that began in this folder after the tab was started.
  - **State.** `state.md` is rebuilt by alb after every new turn. Everything above a marker line is rebuilt; whatever
    agents or people write below it is kept. This replaces the earlier plan of asking agents to keep the file fresh.
  - **Format drift is real and fast.** The research described codex 0.172 logging messages as `user_message` and
    `agent_message` events. Codex 0.173, installed the same afternoon, logs them only as `item_completed` records. The
    live check caught it; both shapes are read now, and an immediate repeat is dropped for versions that write both.
    Expect this again: every reader has a test per known shape, and an unknown shape is skipped, never a crash.
  - `memory = false` in `~/.alb/config.toml` turns the whole layer off.
- 2026-12-02: **Stage 2 gaps.** agy and gemini are not followed yet (agy keeps a readable export under
  `~/.gemini/antigravity-cli/brain/<id>/`, see the research file). A session the user resumes by hand inside a tab
  (`codex resume`, `/resume`) is not followed. `state.md` only knows the turns of the current alb run; older ones are
  in `transcript.md`. Limit and login-expired records in the logs are not read yet (Stage 4).
- 2026-12-02: **Before Stage 3.** Two things need the author: (1) the routing table in section 3, now that agy turns out to
  serve Claude and GPT models as well as Gemini; (2) nothing else. The router's first technical job is telling "input
  box is on screen" from a start-up question, for each CLI.
- 2026-12-02: **Decision (author): agy is a second source of Claude, as well as the way to Gemini.** When Claude Max is
  out, the same Claude model through agy comes before switching vendor. Route order is therefore: claude, then the
  matching Claude model in agy, then the rest.
- 2026-12-02: **Stage 3 built (router v1).** 241 automated tests. Checked live from the home folder with one small
  question per step: a routine task went to Claude on Haiku; a planning task was written to a file and waited for
  approval (declined); a build task moved the same Claude conversation to Sonnet; `@codex` and `@agy` tasks were typed
  once each CLI showed its input box.
  - **Kind of task** comes from its wording (keyword lists, whole words only): planning, routine, otherwise building.
    Planning wins when both kinds of word appear. The lists are `[rules]` in `~/.alb/config.toml`.
  - **Routes** (`[routes]` in the config), first choice that can run wins. Defaults, with the author's decision that agy is
    the second source of Claude:
    plan `claude:fable`, `agy:claude-opus-5-5-high`, `agy:gemini-4-neon-high`, `codex`;
    build `claude:sonnet`, `agy:claude-sonnet-5-5-medium`, `codex`, `agy:gemini-4-neon-medium`;
    routine `claude:haiku`, `agy:gemini-4-hydrogen-low`, `codex`.
    agy offers Claude Opus and Sonnet but no Fable and no Haiku (`agy models`), so Opus stands in for planning and the
    small Gemini model for routine work. Codex entries name no model: its model names (sol, terra, luna, astra) do not
    say which is small, so it runs on whatever it is set to. Quota is not weighed yet.
  - **Asking by name.** `@agent task`, `@model task` (fable, sonnet, haiku, opus, neon, hydrogen), `/pin <agent>`,
    `/unpin`. A CLI's own slash command typed in the prompt bar goes to the agent on screen, not through the router.
  - **The status line says who and why**, for example `⇢ build → claude·sonnet (first choice for build work · same
    conversation, now on sonnet)`. The tab shows the model alb asked for.
  - **alb types only into an input box.** Each CLI's box is recognised on screen (claude and agy: prompt mark between
    two rules; codex: `›` not followed by a numbered option), and must stay up for 0.4 s. A start-up question is never
    answered. After 45 s without an input box the task goes back to the prompt bar with a message. This replaces the
    Stage 1 "press Enter again" rule.
  - **Plans.** A planning task is sent with one added paragraph: write the plan to `<data folder>/plans/<name>.md`,
    change nothing, stop. alb takes the plan as finished when the agent has been silent for 2 s, its input box is
    showing and the file exists (or 6 s without a file). It then asks: Enter builds, `n` stops, `e` names the file to
    edit. No other key does anything, and the keyboard is not pulled away from someone typing to the agent. Building is
    routed as a new task with a preference for the agent that wrote the plan.
- 2026-12-02: **Claude Code's `/model` command is not used. Decision changed after a live test.** Typing
  `/model haiku` into Claude Code printed "Set model to Haiku 5.5 and saved as your default for new sessions": it
  rewrites the user's saved default in `~/.claude/settings.json`. In a session that already has history it also stops
  on a "Switch model?" confirmation. alb did this once during the test and **changed the author's default from Sonnet 5.5 to
  Haiku 5.5 for about eight minutes** (15:35 to 15:43 EST). It was put back with Claude Code's own `/model sonnet`;
  Sonnet 5.5 is what the author's own logs show was last set (Dec 1, 21:38 EST).
  - **Instead:** alb restarts the Claude tab as `claude --model <x> --resume <session id>`. Verified live: the
    conversation carries over (it recalled the first question), the same log file keeps growing so the transcript
    mirror follows it, the flagged model answers, and the saved default is untouched.
  - It needs the session id, which alb has because it starts Claude with `--session-id`. Guards: nothing said yet in
    the tab means a plain restart on the new model; a model fixed in the config is never changed; a busy agent is
    never restarted; a session alb cannot name keeps its model; codex and agy cannot change model in a running
    session yet. Each of these is stated in the status line.
- 2026-12-02: **Seen in agy during the live test** (useful for the Stage 4 detectors, and for the author): "⚠ Individual quota
  reached. Please upgrade your subscription to increase your limits. Resets in 133h16m4s." and "⚠ Sign-in update
  needed ... Run /logout to sign in again." The request was for the small Gemini model. Whether agy's Claude group is
  also used up was not tested.
- 2026-12-02: **Stage 3 gaps.** The router does not know about quota or limits, so it will keep choosing an agent that
  is out (Stage 4). `claude:fable` was not exercised live; the plan flow was run on Haiku with `@haiku`. Classification
  is keywords only ("implement the plan" reads as planning). `e` at the approval question shows the file name rather
  than opening an editor. codex and agy keep their model once something has been said in the tab.
- 2026-12-02: **Stage 4 built (quota and handoff).** 305 automated tests. Checked live from the home folder: a task
  sent to agy, whose Gemini allowance is used up, was refused by agy; alb read the notice, marked the tab, counted
  down three seconds and handed the task to Claude on Haiku, which answered. Claude's and agy's usage figures showed
  in the tab line.
  - **Where quota facts come from. No login tokens, no private APIs, no changes to the user's settings files.**
    Claude Code: its session log records a refused request with the reason and the reset time (limit hit, login
    lost). For "how much is left", Claude Code hands its 5-hour and 7-day figures to whatever command is its status
    line; alb names itself (`alb __statusline <file>`) through the `--settings` flag, for the sessions it starts only,
    and only when the user has no status line of their own. The helper saves the figures and prints nothing.
    Codex: its session log carries both windows after every request, and the usage-limit error.
    agy: `agy usage --json`, agy's own command (no prompt), asked at start and every ten minutes; plus the notice agy
    prints on screen when it refuses a request, which is the only place a refusal shows.
    Gemini CLI: screen notice only, wording not verified.
  - **agy counts each family of models separately** (Gemini models share one allowance, Claude models another), so
    alb files agy's quota per family. Today: Gemini family used up until Dec 8, Claude family about half of its 5-hour
    window left. With the author's "second source of Claude" decision this matters: agy stays in the running for Claude work
    while its Gemini models are out.
  - **Choosing with quota.** Earlier in a route is better. An agent keeps its place while it has at least a quarter of
    its fullest window left; below that its score falls with what is left, so the last of one subscription is not
    spent while another sits idle (in practice it gives way at about 20% left). An agent that is out is skipped until
    its reset. What the user asks for by name is never overruled. The status line gives the reason, for example
    "claude has 10% of its quota left".
  - **Tab marks and usage.** `◐` out of quota, `✗` needs a login. The right end of the tab line shows how full each
    subscription's fullest window is. "↺ claude is available again" is shown when a limit lifts.
  - **Handoff.** When an agent that was working refuses a request (limit or lost login), alb shows
    "⚠ claude hit its limit · handing over to codex in 3s · Esc cancels", then: takes a snapshot, picks the next agent
    afresh, and types a handoff message into it (who it takes over from, to read `state.md`, to check `git status` and
    `git diff`, and the request in the user's words). A pinned agent keeps its task and the user is told. With no
    other agent the user is told.
  - **Snapshot.** A commit of the whole working tree, ignored files aside, stored under `refs/alb/checkpoints/`. It is
    made with a staging area of alb's own, so the branch, the user's staging area and every file are untouched.
    `git checkout <id> -- .` restores one. Only inside a git repository.
  - **State.** `~/.alb/state.json` keeps what is known between runs, so a restarted alb still knows who is out.
  - **A bug only the live run showed:** the first handoff never fired because the main loop sleeps until the app's
    next deadline and a pending handoff did not count as one. Tests drive the clock themselves and missed it. There is
    now a test that the app asks to be woken.
- 2026-12-02: **Decision: no session translation in the handoff.** The design listed converting one CLI's session
  file into another's as the best case. Not built, on purpose: codex changed its log format between two versions on
  the same day, the research found every converter breaking this way, thinking blocks cannot cross vendors, and tool
  names differ. The handoff message plus `state.md` and `transcript.md` carries the work across with nothing to break.
  Worth revisiting only if handoffs turn out to lose too much.
- 2026-12-02: **Stage 4 gaps.** A Claude or Codex limit could not be triggered on demand, so those two paths are
  tested with records in the documented shape, not live. Usage for Claude is captured only when the user has no status
  line of their own (chaining to an existing one is not built). Codex figures appear only after a Codex request.
  Snapshots are never pruned. The `[g]` key to pick another target during the countdown and the `[L]` log-in key are
  not built: a lost login marks the tab and routes around it. agy's tab shows `◐` only while it is on a model of the
  family that is out.
- 2026-12-02: **Stage 5, first half: usage dashboard and background loops.** 320 automated tests.
  - **Dashboard.** `/usage`, or ctrl+u in the empty prompt bar (with text in the bar ctrl+u still clears the line, and
    inside an agent it is the agent's own key, which is why it is not taken everywhere). One line per window with a
    bar, the percentage and the time to reset; agy by family; how many tasks went to each agent. Any key closes it.
    Live today: claude week 57%, agy claude 5h 52% and week 26%, agy gemini out for 5d 12h, codex unknown until used.
  - **Loops.** `/loop every 10m: <task>` runs the task on a timer in an agent's headless mode (`claude -p`,
    `codex exec`, `agy -p`, `gemini -p`), never in a tab, so it does not take the screen or the keyboard. A fourth
    route, `loop` (default `claude:sonnet`, `codex`, `agy:gemini-4-neon-medium`), is chosen with quota like any other.
    One run at a time per loop; output goes to `<data folder>/jobs/L1/run-N.log`; `/loops` lists them with the last
    result; `/loop stop L1` ends one. A failed run is reported and the loop carries on. A limit met by a run takes
    that agent out, and a loop with nobody to run it waits. Loops end when alb exits. The shortest interval is one
    minute. Checked live with one run on Haiku: answered in about 4 seconds.
  - A headless run uses the user's own permission settings for that CLI. alb adds no permission flags.
- 2026-12-02: **Not built, and why.**
  - *agy in the shared transcript.* agy keeps a readable export per conversation, but nothing in it or in agy's
    prompt history says which conversation belongs to which terminal, and other agy sessions run on this machine at
    the same time. Guessing by "newest" could copy someone else's conversation into a project. Tasks alb sends to agy
    are still known to alb (they are what gets handed over); agy's replies are not in `transcript.md`.
  - *Model-based classifier.* Asking a small model what kind of task something is means a full CLI start per task:
    seconds of delay and tokens on every request. Keywords stay the rule; the lists are in the config.
  - *Log-in key, `[g]` during a handoff, opening an editor on a plan, split panes.*
- 2026-12-02: **alb is now tested as a real program in a real terminal session, by a harness, not by hand.**
  `tests/real_terminal.rs` starts the actual `alb` binary in a pseudo-terminal and plays the terminal around it: it
  answers alb's start-up questions the way Ghostty, kitty and WezTerm do (kitty keyboard protocol, colours), types
  keys in the protocol's encoding, and checks byte for byte what the agent receives. Covered: shift+enter arrives as
  "new line", escape, ctrl and alt keys, shift+tab, arrows, composed text (Korean), paste, the mouse wheel, `ctrl+\`
  staying with alb, the protocol being switched on only when the terminal has it and off again on exit, a terminal
  without the protocol, and an agent's colour question getting the real terminal's answer. This closes the "not
  verified" note on the kitty keyboard path from Stage 1. 323 unit tests and 6 end-to-end tests.
- 2026-12-02: **Two fixes from the author's first screenshot of alb in a real terminal.**
  - The status line helper printed nothing, and Claude Code draws its status row regardless, so there was an empty
    row under Claude's input box. The helper now prints Claude's usage there ("usage · 5h 12% · week 57%", or "usage ·
    shown after the first reply"). `claude_usage = false` in the config turns the capture off, and the row with it.
  - The status line began with `⇢`, which his font does not have: the fallback glyph spilled into the next cell. It
    now begins with `›`, which the prompt bar already used.
- 2026-12-02: **Backed up.** Everything is committed and pushed to a private GitHub repository,
  `Arephan/agent-load-balancer`, branch `main`. Earlier notes in this log that say nothing was committed describe the
  state before this entry. Commits go out under the `arephan` identity; always use `git -C <this repo>`.
- 2026-12-02: **Typing now goes through alb by default ("auto"). Decision 1 in USER_FLOWS.md is changed, at the author's
  request.** His first real session: he typed into Claude's own input box, nothing was routed, and he asked "does it
  change? ... do I have to change it myself? ... I was hoping for some like auto one". The hybrid model made the
  user press `ctrl+\` for every new task, and nothing on screen made that obvious enough.
  - *One place to type.* With `auto = true` (the default) the prompt bar is where typing rests, from the first
    frame. Enter sends the message through the router. The bar shows where typing goes while it is empty ("type here
    · alb picks the agent and model").
  - *The CLI still behaves like itself.* Keys that are not text and that the bar has no use for go to the agent on
    screen: Esc interrupts, shift+tab changes the permission mode, arrows and page keys work. A draft in the bar
    keeps its editing keys and survives an Esc. Shift+Enter and Alt+Enter start a new line in the bar.
  - *Questions.* When the agent's input box has been gone for a quarter of a second, what is on screen counts as a
    question (permission, menu, trust, login) and every key goes to the agent until the box is back. Before the
    box has ever shown, the screen must also have stood still for 1.5 seconds, so a CLI that is still starting does
    not swallow the first words typed. A message already begun in the bar is never split. Both waits are reachable
    from `next_deadline`.
  - *`ctrl+\`* types one message straight into the agent (for its own completion and menus). After Enter, typing
    is alb's again, so nobody stays in direct mode by accident.
  - *Only for CLIs alb can read.* The bar is the resting place on claude, codex and agy tabs. On a tab running a
    program alb has no input-box pattern for, typing still goes to the program.
  - *Follow-ups.* With every message routed, most messages are follow-ups. `Ask.stay` names the agent the
    conversation on screen is with; it keeps the message while it can run and has at least 25% of its quota left.
    The model still follows the kind of work, so Claude moves between Haiku, Sonnet and Fable inside one
    conversation by the existing resume. Below 25% the choice is free again. A message that leaves the
    conversation's agent carries one paragraph saying which agent held the conversation and to read `state.md` and
    the git state if the request depends on it. The paragraph is left out of `transcript.md`.
  - *Classifier, tightened because it now sees every message.* A planning word that follows "the", "that", "our"
    and the like names an existing plan and does not start the planning flow ("the plan looks good, go ahead").
    Routine is only for messages of at most 12 words: the author's own first message ("take a look at my product
    analytics, what is something exciting? ...") contained "what is" and would have gone to Haiku.
  - *A waiting plan.* In auto mode Enter on its own builds it, Esc drops it, and anything typed is sent to the
    planner as a change request (the same plan file is revised and approval is asked again). `n` and `e` are
    letters there.
  - *Resume of an empty session.* Checked live: `claude --resume <id>` for a session in which nothing was said
    prints "No conversation found with session ID" and exits 1, and Claude Code creates the session log only with
    the first message. Before a model change alb now asks the mirror whether that log exists and starts fresh when
    it does not. Keys the bar passes on no longer mark the session as used.
  - *A question above the input box.* Seen live on claude 2.1.335: "Teach auto mode about your environment?" was
    drawn above the input box with the box still on screen, and Enter would have answered "Yes". `ready.rs` now
    treats a list of choices right above Claude's box (an indented mark with a line lined up under its text) as
    "not ready", which also covers the slash-command menu.
  - Checked live with real Claude in a private tmux session, two small prompts: "what is 2+2?" went to Haiku on a
    fresh start; "now add 3 to that..." stayed in the conversation, restarted on Sonnet with resume, and answered 7.
    Shift+tab reached Claude. `/status` opened Claude's dialog, alb showed "claude is asking · your keys go to it",
    Esc closed it and typing was back in the bar. Not checked live: codex and agy in auto mode, a real permission
    question (the author runs with permissions bypassed), a plan on Fable.
  - Seen in that session: Claude Code reports "Claude Ultra account", week 27% used for all models and a separate
    weekly figure for Fable (2%). The status line data alb reads has only the all-models figure. A limit that
    names one model ("You've hit your Opus limit") still takes the whole of `claude` out in alb; filing it under
    that model, as is done for agy's families, is open.
  - 356 unit tests and 7 end-to-end tests. The end-to-end suite now also drives the real binary with a stand-in
    named `claude`: text waits in the bar, Enter starts the stand-in on the chosen model and delivers the message,
    Esc reaches it.
- 2026-12-03: **Report: "it's not rerouting to other ones, just stays on claude". The router was a failover, not a
  balancer. Fixed.** His transcript showed every message of two days going to claude. Nothing was broken: two rules
  did exactly what the Stage 4 and auto-mode entries above describe. (1) In a free choice an agent kept its place
  while it had a quarter of its quota left, claude is first in every route, and claude stood at 66% left, so no
  other agent could score higher. (2) In auto mode every message after the first counted as a follow-up and stayed
  with the agent on screen. Together: nothing leaves claude until it is nearly empty, which is not what locked
  decision 4 ("true load balancing") says.
  - *Choosing.* A free choice now goes to the most quota left: score = share of quota left × 0.9 for each place
    down the route. The order of a route is a lean of about a tenth per place, where it used to be a wall. With
    his figures of that morning (claude 66% left, agy's Claude models 74%, codex untouched) a new task goes to
    codex; when codex has used about a fifth, to agy's Claude; and so on, so the subscriptions drain together. The
    reason in the status line reads "more quota left than claude at 66%". Planning is balanced like the rest, so a
    plan can land on codex while Fable has quota: if that turns out wrong, the lean is the thing to make per route.
  - *Task boundary.* A conversation is over after 15 minutes in which nothing was said to the agent and the agent
    did no work (`talk.rs`). The next message is then a new task and gets a free choice. Work is told from a redraw
    by its length: an agent at work draws for seconds on end (spinner, reply), a resize or the window getting the
    focus back is one burst. Measured live with `ALB_TRACE_DIR`: claude, codex and agy each wrote 0 bytes while
    idle (90, 90 and 45 seconds). Fifteen minutes is a first guess from his own log, where follow-ups came 3 to 4
    minutes after a reply and new subjects after 29 and 55. It is not in the config yet.
  - *The note still travels.* A message that goes to another agent than the one last talked to carries the
    paragraph that points at `state.md`, also after a silence: "ok, build fixes 1 to 3" half an hour later must
    not arrive without its subject.
  - *Unchanged:* a follow-up inside a live conversation stays while its agent has a quarter of its quota left;
    `@agent`, `@model` and `/pin` are never overruled; an agent that is out is skipped; a waiting plan keeps its
    author.
  - Checked live from the home folder, shared memory off so his two running sessions' transcript was not written
    to, two small prompts: "what is 2+2?" showed "routine → codex (more quota left than claude at 66%)" and codex
    answered; "and times 3?" showed "build → codex (same conversation)" and stayed. This is also the first live run
    of codex in auto mode. Not checked live: the 15 minute boundary (covered by tests with stand-in CLIs and a
    short clock), agy in auto mode.
  - Open: an agent whose usage alb cannot read counts as full (codex before its first request; claude when the
    user has a status line of their own) and so draws work until its figures appear or it refuses. Codex entries
    carry no model, and his codex is set to its largest one at maximum effort, which the "2+2" above ran on.
  - 365 unit tests and 7 end-to-end tests.
- 2026-12-03: **Report: "how do i exit alb? when i do ctrl c, it kills claude, not alb". ctrl+c twice now quits alb
  wherever the keys are going.** At the resting bar ctrl+c twice already quit alb (checked in tmux and in a herdr
  tab, where his sessions run). The one path by which ctrl+c reaches a CLI in auto mode is when that CLI has the
  keys: a question on its screen ("claude is asking · your keys go to it") or after `ctrl+\`. Both presses then
  went to the CLI, whose answer to the second is to exit, leaving alb open on a dead tab. Which of the two he was in
  is not known. Now the first press goes to the CLI as before and arms the quit with the usual notice; a second
  ctrl+c (or ctrl+d) within three seconds quits alb and is not passed on. Only on claude, codex and agy tabs: in a
  program alb cannot read, such as a shell, ctrl+c twice stops a command and stays that program's. Checked live
  with real Claude after `ctrl+\`: the first press showed Claude's "Press Ctrl-C again to exit" and alb's notice,
  the second closed alb. 369 unit tests and 7 end-to-end tests.
- 2026-12-03: **Natural-language plan approval no longer loops back into planning.** While a finished plan waited,
  auto mode treated every non-empty message as a revision. Thus "The plan is approved build it now" was sent to the
  planner with alb's "the plan still needs approval" suffix. A clear typed approval now follows the same build path
  as Enter. The check is conservative: negations, questions and messages that also request a change remain revision
  requests. Added the reported sentence as an end-to-end app regression plus focused wording tests.
- 2026-12-04: **Prepared for open source.** MIT license, a README, and package metadata in `Cargo.toml`. The first
  handoff note was removed (the journal covers it) and personal details were taken out of the docs and comments. The
  repository note in `AGENTS.md` now says it is public and that nothing personal goes into a commit. No code changed.
