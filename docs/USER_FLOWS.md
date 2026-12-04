# Agent Load Balancer: User Flows (draft v1)

Legend: `●` active pane · `○` idle · `◐` cooling down · `✗` needs login

As built (2026-12-04), a tab that is not on screen also shows `↻` while its agent works, `?` when it asks the user
something and `✓` when it has finished since it was last looked at.

---

## Flow 1: First launch (`alb` in a repo)
```
$ alb
┌─ Agent Load Balancer ────────────────────────────────────────────┐
│  Checking your agents…                                           │
│   ✓ claude   v2.x   logged in   Max 20x     5h window: 12% used  │
│   ✓ codex    v0.x   logged in   ChatGPT     weekly:   30% used   │
│   ✗ agy      v1.x   login expired                                │
│                                                                  │
│  Memory: linked CLAUDE.md ↔ AGENTS.md ↔ GEMINI.md → .alb/memory  │
│                                                                  │
│  [L] log into agy now   [S] skip (route around it)   [Enter] go  │
└──────────────────────────────────────────────────────────────────┘
```
Pressing `L` opens the real `agy` login in a pane; ALB never touches the token.

---

## Flow 2: Just ask (auto-routing, no model choice)
```
┌ claude·sonnet ● │ codex ○ │ agy ○ ──────── claude 12% · codex 30% ┐
│ > add rate limiting to the /login endpoint                         │
│                                                                    │
│ ⏺ I'll add a token-bucket limiter in middleware/rate_limit.rs…     │
│   (real Claude Code UI, full fidelity)                             │
│                                                                    │
├────────────────────────────────────────────────────────────────────┤
│ ⇢ build → claude·sonnet  (best fit, plenty of quota)     @ override│
└────────────────────────────────────────────────────────────────────┘
```
Bottom line always explains *what* was picked and *why*.

As built (2026-12-04): the line also answers before Enter. While a message is in the bar it reads
`↵ build → claude·sonnet (first choice for build work)`, from the same decision that Enter will act on. When the
message is about to leave the agent on screen and could stay there, the line ends in `· @claude keeps it here`.
A message that begins with `!` is a line for the agent's own shell mode. It goes as typed to the agent on screen,
alb adds nothing to it, and the line says so.

---

## Flow 3: Plan → Build (model switch inside same vendor, no context loss)
```
> redesign the auth system to support SSO

⇢ plan → claude·fable  (planning task)
  …Fable writes plan → saved to .alb/plans/sso.md
  ✓ plan done.  Build it?  [Enter] yes  [e] edit plan  [n] stop

⇢ build → claude·sonnet  (/model sonnet: same session, full context)
```
As built (2026-12-02): the switch is a restart on the same session (`--resume <id> --model sonnet`), not `/model`,
which would rewrite the user's saved default. Same conversation, full context. The `e` key names the file for now.

---

## Flow 4: Limit hit mid-task → cross-vendor handoff
```
┌ claude·sonnet ◐ │ codex ● │ agy ○ ─────── claude resets 3:00pm ┐
│ ⚠ Claude 5-hour limit reached.                                 │
│   ✓ git checkpoint  a1b2c3 "alb: before handoff"               │
│   ✓ session translated → codex (42 turns, 18 tool calls)       │
│   ✓ state.md + diff attached                                   │
│   → resuming in codex… (auto in 3s · [Esc] cancel · [g] agy)   │
├────────────────────────────────────────────────────────────────┤
│ codex> Continuing: rate limiter done, tests for 429 remain…    │
└────────────────────────────────────────────────────────────────┘
```
At 3:00pm: `↺ claude available again: switch back at next task boundary.`

As built (2026-12-02): the three lines are one status line, "⚠ claude hit its limit · handing over to codex in 3s ·
Esc cancels". The snapshot is a commit under `refs/alb/checkpoints/` that leaves the branch and staging area alone.
There is no session translation: the next agent gets a handoff message and reads `.alb/state.md`. The `[g]` key is
not built.

As built (2026-12-04): the handoff message leads with the request and carries what was said since the next agent
last took part (each request, the files changed for it and the last reply), so the agent can start without reading
anything first. A message sent to another agent with `@` gets the same. `.alb/transcript.md` stays the whole record.

---

## Flow 5: Override when you *do* care
```
> @neon review this whole repo for dead code      → forces agy·neon
> @fable                                          → next task only
> /pin codex                                      → stick to codex until /unpin
```

---

## Flow 6: Background job loops
```
> /loop every 10m: run tests, fix any failures, commit

⇢ loop → claude·sonnet headless (claude -p)   id: L1
┌ Jobs ──────────────────────────────────────────────────┐
│ L1  tests+fix   sonnet   run #4   ✓ green   next 6m    │
│ L2  lint sweep  haiku    run #12  ✓          next 1m   │
└────────────────────────────────────────────────────────┘
```
Loops never steal focus from your main pane.

---

## Flow 7: Usage dashboard (`Ctrl-U`)
```
┌ Usage ─────────────────────────────────────────────────────────┐
│ claude  Max 20x   5h ████████░░ 78%  resets 3:00pm             │
│                   wk ███░░░░░░░ 31%                            │
│ codex   ChatGPT   5h ██░░░░░░░░ 22%   wk ████░░░░░░ 41%         │
│ agy     AI Pro    day █░░░░░░░░░ 9%                             │
│ Today: 61% of tasks → claude, 27% codex, 12% agy               │
└────────────────────────────────────────────────────────────────┘
```
As built (2026-12-04): each window also says where it is heading at the rate it has been used since it began
(`runs out in ~35h`, `~40% will go unused`, `on pace`). Under the windows the page says where a new build, plan and
routine task would go right now, with the reason, and that a message in a conversation stays with its agent.

---

## Flow 8: Re-login needed
```
⚠ codex: session expired.  Routing around it.
  [L] log in now (opens codex login pane)   [Later]
```

---

## Decisions (locked 2026-12-02)
1. **Input:** ~~Hybrid: ALB prompt bar for *new tasks* (routed); native agent box for follow-ups & permission
   prompts.~~ **Changed by the author on 2026-12-02 after first real use** ("I was hoping for some like auto one"): typing
   goes to the ALB prompt bar by default and every message is routed. Follow-ups stay with the agent that holds the
   conversation while it has quota to spare. Keys that are not text (Esc, shift+tab, arrows) go to the agent on
   screen, and a question from the agent (permission, menu, trust) gets all keys until it is answered. `ctrl+\`
   types one message straight into the agent. `auto = false` in the config brings the hybrid model back.
   *As built since 2026-12-04, after the author used it and asked for it to be made convenient:* three keys moved.
   The up arrow in the bar brings back earlier messages and no longer goes to the agent, whose own history would
   land in its input box under alb's next message. It still goes to the agent while one of the agent's own lists
   is being walked (an arrow went to it within the last 30 seconds and no other key since). A slash typed into the
   empty bar goes straight to the agent, key by key, so the CLI's own menu of commands shows; alb follows what is
   typed, runs the command itself when it is one of its own, and takes a half-typed one back on Esc. Shift with the
   left and right arrows shows the previous and next tab.
   *Changed on 2026-12-04, after the author found alb changing agents when it was not expected:* a follow-up stays
   with the agent that holds the conversation for as long as that agent can run at all. How much quota it has left
   is no longer a reason to move, and a quick question no longer changes the model the conversation is on.
2. **Handoff:** automatic (brief 3s cancel window shown, no confirmation required).
3. **Layout:** one full-screen agent + tabs.
4. **Re-balancing:** at every task boundary the router re-scores all providers (true load balancing,
   not just "return to preferred after cooldown"). *As built since 2026-12-03:* a new task goes to the subscription
   with the most quota left, the route order deciding when they are about even. A task boundary is 15 minutes with
   nothing said and no agent at work. Until then messages are follow-ups and stay where the conversation is.
   *Changed on 2026-12-04:* quota is judged against the clock. A subscription has to spare the share of its quota
   that is left minus the share of time left before the reset, in the window where that is smallest, so 80% used
   with a day to go is fine and 80% used with five days to go is not. A new task goes where there is the most to
   spare. At a task boundary the agent on screen keeps the next message unless another choice is clearly better off.
5. **Plan approval:** ALWAYS pause for user approval after a plan before building. Enter on its own or an
   unambiguous typed approval (for example, "approved" or "looks good, go ahead") builds it; Esc stops; anything
   that asks for a change goes back to the planner and must be approved again.
