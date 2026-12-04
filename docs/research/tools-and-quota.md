# Third-party tools, official quota sources, and on-screen strings

Research date: 2026-12-02. Web reading only (search, raw README fetches, shallow clones of openai/codex and google-gemini/gemini-cli to grep source; nothing installed or run). Anything marked "unconfirmed" was not verified.

## Summary of verdicts (10 lines)

1. authsec-bridge: REAL (authsec-ai/authsec-bridge, Python, no license file, 9 stars, last push 2026-05-08). Local session files only. Verdict: use as reference for file formats.
2. tandem: REAL but different from the claim (Bhavya6187/tandem, PyPI `tandem-cli`, MIT, Python). Syncs Claude/Codex/opencode sessions locally BUT also reads the CLIs' on-disk credentials and polls vendor account endpoints for rate limits. Verdict: reference for formats only; avoid its rate-limit poller (ban risk).
3. continues: REAL (yigitkonur/cli-continues, npm `cli-continues`, binary `continues`, MIT, TypeScript, 1.6k stars, last push 2026-05-07). Local files only. Verdict: use as reference for file formats (or optional dependency for handoff docs).
4. which-ai-to-use: REAL (WST2002/which-ai-to-use, MIT, JS, 1 star, v0.10.2, 2026-10-28). Reads Claude Code logs, writes HANDOFF.md. Verdict: not relevant (tiny, we do this better).
5. ai-usage-cli: REAL (npm `ai-usage-cli` 0.1.4, MIT, Node, July 2026, no repo link in registry). Runs `claude -p /usage` and reads Codex rollout files. Verdict: use as reference (the idea is ban-safe and is exactly our approach).
6. fuelcheck: closest real match is crate `fuelcheck-cli` (chasebuild/fuelcheck-cli, Rust, 15 stars, no license found, Feb 2026). Uses OAuth/web/api sources. Verdict: avoid (ban risk). No package named exactly `fuelcheck` on npm or PyPI.
7. CC Switch: REAL (farion1231/cc-switch, MIT, Rust/Tauri, ~159k stars, pushed daily, latest v4.0.47 2026-12-02). It switches API providers/config for the CLIs. Verdict: not relevant (it swaps provider config and runs a local proxy; not a quota or session tool). Related CodexBar (steipete) is "avoid".
8. Moonfold: not found.
9. ccusage: REAL and very active (now github.com/ccusage/ccusage, formerly ryoppippi/ccusage; MIT; Rust; 19.7k stars; v20.1.2, 2026-11-25). Covers Claude Code, Codex, Gemini CLI, Antigravity and about 16 more from local files only. Verdict: use as reference for file formats; optional dependency for token and cost numbers (not for remaining quota).
10. Best other converters: xhluca/session-migrate, ahmojo/codex-claude-transfer, kaseban/baton, agent-session-bridge (all local-file-only). Official quota sources exist for Claude (statusline `rate_limits`) and Codex (rollout `token_count` events with `rate_limits`); Gemini and Antigravity only expose quota inside their own TUI (`/stats model`, `/usage`).

---

## Part 1: tool-by-tool findings

Data-access column is the deciding factor for the ban-safe rule.

| # | Name asked | Real project | URL | Language / license | Last activity | Popularity | Data access | Verdict |
|---|---|---|---|---|---|---|---|---|
| 1 | authsec-bridge | authsec-ai/authsec-bridge (commands `session-bridge`/`sb`) | https://github.com/authsec-ai/authsec-bridge | Python, GitHub API reports no license | pushed 2026-05-08 | 9 stars | Reads session files from disk, rewrites them in the target CLI's schema. No network, no credentials (per README). | reference for file formats |
| 2 | tandem | Bhavya6187/tandem (PyPI `tandem-cli` 0.5.2) | https://github.com/Bhavya6187/tandem , https://pypi.org/project/tandem-cli/ | Python, MIT | pushed 2026-11-01; latest PyPI upload 2026-09-06 | 14 stars | Translates transcripts between Claude Code, Codex, opencode via local files. The 0.5 tab-bar rate limits come from "the same account endpoints that claude's /usage and codex's /status call, using the credentials those CLIs already keep on disk". Can be turned off with `rate_limits = false`. | reference for formats; avoid the poller |
| 3 | continues | yigitkonur/cli-continues (npm `cli-continues`, bins `continues`, `cont`) | https://github.com/yigitkonur/cli-continues | TypeScript, MIT | pushed 2026-05-07; npm latest 2.4.3 (2026-02-19) | 1.6k stars | Scans each tool's session dir (JSONL/JSON/SQLite/YAML), builds a handoff document and injects it into the target. 16 tools incl. Claude, Codex, Gemini, Antigravity. Same-tool resume is native. README says context injection, not session migration. No credentials. | reference for formats / optional dependency |
| 4 | which-ai-to-use | WST2002/which-ai-to-use (npm same name) | https://github.com/WST2002/which-ai-to-use | JavaScript, MIT | v0.10.2, 2026-10-28 | 1 star | Reads Claude Code's own logs ("numbers only"), estimates the 5h window from token counts, writes HANDOFF.md. Local only. | not relevant |
| 5 | ai-usage-cli | npm `ai-usage-cli` by dawichi | https://www.npmjs.com/package/ai-usage-cli | Node, MIT | 0.1.4, 2026-07-18 (created 2026-06-10) | tiny, no repo link in registry | Runs `claude -p /usage` and parses it; reads recent Codex snapshots in `~/.codex/sessions`. README: "does not make network requests ... or require API keys". Flags Codex data stale after reset time. | reference (same approach we want) |
| 6 | fuelcheck | `fuelcheck-cli` crate (chasebuild/fuelcheck-cli); inspired by CodexBar | https://github.com/chasebuild/fuelcheck-cli , https://crates.io/crates/fuelcheck-cli | Rust, license not shown | v0.1.5, 2026-02-22 | 15 stars, 111 crate downloads at check time | "Configurable sources per provider (oauth, web, api, cli, local)"; `setup` detects local credentials. Uses OAuth tokens. | avoid (ban risk) |
| 7 | CC Switch | farion1231/cc-switch (CLI port: saladday/cc-switch-cli, 5.6k stars) | https://github.com/farion1231/cc-switch | Rust (Tauri), MIT | v4.0.47, 2026-12-02 | ~159k stars | Desktop manager that switches API providers/config, MCP, skills, prompts for Claude Code, Codex, Gemini, OpenCode and others; README is mostly API-relay sponsors; third-party article says it has a local proxy with failover. Does not read subscription quota (unconfirmed beyond README). | not relevant |
| 8 | Moonfold | no match | none | - | - | - | Two searches, nothing. Search surfaced other handoff tools instead (TStansel/handoff, elruleh/loghop, alwaysnix/sessionfs). | not found |
| 9 | ccusage | ccusage/ccusage (moved from ryoppippi/ccusage; npm `ccusage` 20.1.2; `@ccusage/codex` 19.0.0 is the old split package) | https://github.com/ccusage/ccusage | Rust (was TypeScript), MIT | v20.1.2, 2026-11-25; pushed 2026-12-02 | 19.7k stars | Local files only: Claude `~/.claude` projects, Codex `${CODEX_HOME:-~/.codex}`, Gemini `${GEMINI_DATA_DIR:-~/.gemini/tmp}`, Antigravity `~/.gemini/antigravity*` or `~/.config/antigravity`, plus about 16 others. Reports tokens and estimated cost, not remaining quota. | reference for formats; optional dependency for cost |

Notes:
- npm `tandem` is an unrelated 2022 package (BSD). npm `authsec-bridge` and `moonfold` do not exist; PyPI has no `authsec-bridge` or `fuelcheck`.
- CodexBar (https://github.com/steipete/CodexBar, MIT, Swift, 23.5k stars, v0.85.0 2026-11-21) is the tool fuelcheck copies. Its docs state it reuses "OAuth, device flow, API keys, browser cookies, local files"; the Codex path "Reads OAuth tokens from ~/.codex/auth.json", Gemini uses "OAuth-backed quota API using Gemini CLI credentials", Claude uses OAuth API or browser cookies. Verdict: avoid (ban risk).

### Other converters / resumers found

| Tool | URL | Lang / license | Activity | What it does | Data access | Verdict |
|---|---|---|---|---|---|---|
| session-migrate | https://github.com/xhluca/session-migrate | Python, MIT, 192 stars | pushed 2026-11-19 | Migrates sessions across 18 harnesses (Claude Code, Codex, Antigravity, OpenCode, ...), aims for a natively resumable session | local files | reference for formats |
| codex-claude-transfer (`cct`) | https://github.com/ahmojo/codex-claude-transfer | Go, MIT, 85 stars | pushed 2026-12-01 | Moves Codex and Claude Code sessions between machines; translates between the two | local, "no cloud, no account" | reference for formats |
| baton | https://github.com/kaseban/baton | Rust, Apache-2.0, 29 stars | pushed 2026-10-16 | Lossless round-trip converter between Claude Code, Codex, OpenCode, Zed, Aider, Gemini CLI, Cursor, Cline; MCP server + CLI | local | reference for formats (Rust, closest to our stack) |
| agent-session-bridge | https://github.com/connectwithprakash/agent-session-bridge | Python, MIT, 1 star | pushed 2026-08-04 (PyPI 0.5.0) | Export a session from Claude Code, Codex or Hermes and resume in another | local | reference |
| session-sync | https://github.com/npow/session-sync | TypeScript, license NOASSERTION, 1 star | pushed 2026-03-09 | Claude Code hooks translate tool calls into Codex session format (one direction) | local | not relevant |
| dotclaude / dotbabel handoff | https://github.com/kaiohenricunha/dotclaude | JS, MIT | pushed 2026-12-02 | Portable handoff across Claude, Codex, Copilot, Gemini, pushes to a private git repo | local + git | not relevant |

Practical read: for converting formats in Rust, baton plus the observed-format docs in tandem (https://github.com/Bhavya6187/tandem/blob/main/docs/formats.md, not read in full) are the best references. Several of these report format drift (tandem 0.5.1 notes claude 2.1.26x and codex 0.153 changed record shapes and that codex now holds a writer lock on open threads; authsec-bridge notes Codex >= 0.128 session picker moved to SQLite so bridged sessions may not list, resume by UUID works). Treat cross-CLI session conversion as fragile.

---

## Part 2: official, ban-safe ways to read remaining quota

### Claude Code

Source: https://code.claude.com/docs/en/statusline (statusline JSON on stdin).

Yes, the statusline JSON includes a `rate_limits` object. Fields, quoted from the docs table:
- `rate_limits.five_hour.used_percentage`, `rate_limits.seven_day.used_percentage`: "Percentage of the 5-hour or 7-day rate limit consumed, from 0 to 100"
- `rate_limits.five_hour.resets_at`, `rate_limits.seven_day.resets_at`: "Unix epoch seconds when the 5-hour or 7-day rate limit window resets"
- `rate_limits.spend_limit.used_percentage` / `.resets_at`: only behind a Claude apps gateway; needs v2.1.251+. `used_usd`, `limit_usd`, `period` need v2.1.284+ (gateway too).

Caveats, verbatim from the docs: "`rate_limits`: appears only for claude.ai Pro, Max, and Ultra subscribers ... it appears only after the first API response in the session. Each window (`five_hour`, `seven_day`, `spend_limit`) may be independently absent, and Claude Code drops a window once its `resets_at` time passes." Example JSON in the docs: `"rate_limits": {"five_hour": {"used_percentage": 23.5, "resets_at": 1738425600}, "seven_day": {"used_percentage": 41.2, "resets_at": 1738857600}, ...}`. The statusline script is re-run on new assistant message, `/compact`, permission mode change, an optional `refreshInterval`, and when a window reaches its `resets_at`.

Version: the CHANGELOG (https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md) line "Added `rate_limits` field to statusline scripts for displaying Claude.ai rate limit usage (5-hour and 7-day windows with `used_percentage` and `resets_at`)" sits under heading 2.1.80 in my copy of the file (inferred from position; treat as "2.1.80" with moderate confidence). Bug history: issue https://github.com/anthropics/claude-code/issues/45133 reported the fields missing in v2.1.96 (closed April 2026 per a mirror; unconfirmed in detail). A later fix is logged: "Fixed the status line `rate_limits` fields and `/usage` still showing a rate-limit window's pre-reset usage percentage after the window reset while the session was idle".

Design consequence for alb: the statusline command is run by Claude Code, as the user, with the data Claude Code already has. Setting `statusLine.command` in the user's settings for the PTY-run session (or a per-profile settings file) to a tiny script that appends the JSON to a local file gives per-account quota with zero token access. The window is absent before the first API response and after reset, so treat absence as "unknown", not 0.

Hooks (https://code.claude.com/docs/en/hooks): no quota fields found. The relevant event is `StopFailure`, input fields `error`, `error_details`, `last_assistant_message`. `error` values: `rate_limit`, `authentication_failed`, `oauth_org_not_allowed`, `account_on_hold`, `billing_error`, `invalid_request`, `model_not_found`, `server_error`, `max_output_tokens`, `cloud_credential_error`, `unknown`. `last_assistant_message` carries "the API error string itself, such as `"API Error: Rate limit reached"`". This is a clean, structured trigger for "limit hit" and "logged out" without screen scraping (note: output is ignored, side effects only, which is fine for logging to a file).

`/usage` shows plan limits and when they reset (per https://code.claude.com/docs/en/errors.md "Run `/usage` to see your plan limits and when they reset"). Exact layout not documented in what I read. `claude -p /usage` is used by ai-usage-cli as a non-interactive read (third-party claim, unconfirmed by official docs). `/status` content was not confirmed for quota.

### Codex CLI

Source: open-source code, openai/codex at commit of 2026-12-02 (https://github.com/openai/codex).
- Rollout files persist `token_count` events: `codex-rs/rollout/src/policy.rs` lists `EventMsg::TokenCount(_)` among persisted events. `TokenCountEvent { info, rate_limits: Option<RateLimitSnapshot> }` (`codex-rs/protocol/src/protocol.rs`).
- `RateLimitSnapshot` fields: `limit_id`, `limit_name`, `normal_model_slug`, `primary`, `secondary`, `credits`, `individual_limit`, `spend_control_reached`, `plan_type`.
- `RateLimitWindow` fields: `used_percent` ("Percentage of the allowance consumed during the window. Can exceed 100."), `window_minutes` ("Rolling window duration, in minutes."), `resets_at` ("Unix timestamp (seconds since epoch) when the window resets.").
- So yes: used percent, window and reset are written to local rollout JSONL (under `~/.codex/sessions/`, which is also what ai-usage-cli reads, with window 300 min and 10080 min in its sample). Data is only as fresh as the last Codex request; stale once `resets_at` has passed.
- `/status` card (`codex-rs/tui/src/status/`): rows labelled "Limits", "5h limit", "Weekly limit". Snapshot sample: `5h limit:        [███████████░░░░░░░░░] 55% left (resets 09:25)` and `Weekly limit:    [██████████████░░░░░░] 70% left (resets 09:55)`.

### Gemini CLI

Source: https://github.com/google-gemini/gemini-cli docs/reference/commands.md.
- `/stats` has sub-commands `session`, `model` ("Show model-specific usage statistics, including token counts and quota information"), `tools`, `heatmap`.
- Quota data comes from a backend call: `packages/core/src/code_assist/server.ts` has `retrieveUserQuota`, response type has `remainingFraction` and `resetTime` (`code_assist/types.ts`). That is the CLI's own authenticated call; reading it ourselves would mean using its token, which we must not do. Locally only token usage is recorded (chat files under `~/.gemini/tmp/.../chats/`, which ccusage parses). No local remaining-quota file found: unconfirmed that none exists.
- Gemini CLI also has `/stats heatmap` for local daily token usage.

### Antigravity CLI (`agy`)

Source: https://antigravity.google/docs/cli/commands/usage (page for CLI; one search summary says v1.1.3).
- `/usage` (alias `/quota`): "refreshes your model configuration and quota status from the backend and opens an interactive TUI panel." It shows "Your remaining quota for each model group, such as Gemini models (Gemini Flash and Gemini Pro) and Claude and GPT models. The models in a group share a weekly limit and a five-hour limit." "The CLI automatically triggers a fresh check of your quotas on disk and from the backend service when you open this panel."
- Nothing documented about a machine-readable output or local quota file. Community reports say the panel only updates on reopening (https://discuss.ai.google.dev/t/gemini-cli-antigravity-cli-day-1-impressions-only-updates-usage-after-quit-and-reload/146374). CodexBar claims a "local language server probe" for Antigravity, which we should not copy (unconfirmed, third-party).
- `agy auth status`, `agy auth login`, `agy auth logout` are mentioned by Google staff in forum threads (user-reported, not official docs).

---

## Part 3: exact on-screen strings

### Claude Code (official: https://code.claude.com/docs/en/errors.md)

Usage limit hit, verbatim from the docs block:
```
You've hit your session limit · resets 3:45pm
You've hit your weekly limit · resets Mon 12:00am
You've hit your Opus limit · resets 3:45pm
You've hit your Sonnet limit · resets 3:45pm
```
Other limit variants listed in the same table: `Usage credits required for 1M context`, `Usage credits ran out before the response was finished.`, `Server is temporarily limiting requests`, `Request rejected (429)`, `Credit balance is too low`, `You've hit your monthly spend limit` / `You've hit your individual spend limit` / `You've hit your org's monthly spend limit` / `You've hit your channel's monthly spend limit` / `You've hit your team's shared budget` / `You've hit your individual usage limit`, `spend limit reached`.

Auto-wait lines (https://code.claude.com/docs/en/interactive-mode.md, "Wait for a usage limit to reset", v2.1.234+):
```
Usage limit reached · limit resets 3:45pm
Continuing automatically at 3:45pm · Esc to cancel
```
Note: the older "5-hour limit reached ∙ resets 3pm" wording from the task brief is from older versions; the current docs use "session limit". I did not find the old string in current docs; treat the old form as unconfirmed for current versions and match loosely on `limit` + `resets`. Also note the reset time is local clock time without a date for session limits, "Mon 12:00am" style for weekly.

Logged out / expired, verbatim from the same page:
- `Not logged in · Please run /login` (no valid credential; Desktop sessions say `Authentication required · Sign in again to continue`)
- `Login expired · Please run /login`; in `-p` mode and the SDK the structured error code is `authentication_failed`. Variant: "Failed to authenticate: OAuth session expired and could not be refreshed". On v2.1.318+ may say `reached its time limit` instead.
- `OAuth token revoked` / `OAuth token has expired`, `Failed to authenticate: OAuth token revoked`
- `Your account does not have access to Claude. Please login again or contact your administrator.`
- `API Error: 401 Invalid authentication credentials`
- `Invalid API key`, `This organization has been disabled`, `Your organization has disabled Claude subscription access`

### Codex CLI (source: https://github.com/openai/codex, `codex-rs/protocol/src/error.rs`, current main)

Note the apostrophe is a typographic one (U+2019) in the source: "You’ve".
- Plus: `You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at <time>.` (or `or try again later.`)
- Pro / ProLite / ProMax: `You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at <time>.`
- Team / Business / Enterprise-type plans: `You’ve hit your usage limit. To get more access now, send a request to your admin or try again at <time>.`
- Free / Go: `You’ve hit your usage limit. Upgrade to Plus to continue using Codex (https://chatgpt.com/explore/plus), or try again at <time>.`
- Enterprise / Edu / unknown plan: `You’ve hit your usage limit. Try again at <time>.` or `... Try again later.`
- Named limit (for example a model-specific limit): `You’ve hit your usage limit for {limit_name}. Switch to another model now, or try again at <time>.`
- Workspace variants: `Your workspace is out of credits. Add credits to continue.`, `Your workspace is out of credits. Ask your workspace owner to refill in order to continue.`, `You hit your spend cap set in your workspace. Increase your spend cap to continue.`, `You hit your spend cap set by the owner of your workspace. Ask an owner to increase your spend cap to continue.`
- `<time>` format (`format_retry_timestamp`): same day `%-I:%M %p` (for example `3:45 PM`), otherwise `%b %-d{st|nd|rd|th}, %Y %-I:%M %p` (for example `Dec 4th, 2026 3:45 PM`), in local time.
- The TUI renders the error with a leading block, e.g. test snapshot `■ You’ve hit your usage limit. To get more access now, send a request to your admin or try again later.` (`codex-rs/tui/src/chatwidget/tests/status_and_layout.rs`).

Logged out / expired (source `codex-rs/login/src/auth/manager.rs` and `codex-rs/cli/src/login.rs`):
- `Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.`
- `... because your refresh token was already used. Please log out and sign in again.`
- `... because your refresh token was revoked. Please log out and sign in again.`
- `Your access token could not be refreshed. Please log out and sign in again.`
- `Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.`
- From `login/src/auth/util.rs`: `Your refresh token has already been used to generate a new access token. Please try signing in again.`
- `codex login status` prints `Not logged in` (stderr) when logged out; `Logged in using ChatGPT` when logged in.
- `codex doctor` prints `auth ... token expired - Run `codex login`.`
- Exact interactive-TUI wording when launched logged out was not confirmed (the TUI shows a sign-in screen; string not extracted).

### Gemini CLI (source: https://github.com/google-gemini/gemini-cli, current main)

Usage limit (interactive dialog, `packages/cli/src/ui/hooks/useQuotaAndFallback.ts`):
```
Usage limit reached for <model>.
Access resets at <time>.        (only when a retry delay is known)
/stats model for usage details
/model to switch models.
/auth to switch to API key.     (only for Login with Google)
```
Capacity variant: `We are currently experiencing high demand for <model>.` / `We apologize and appreciate your patience.` / `Access resets at <time>.` / `/model to switch models.`
Other strings: `You have exhausted your daily quota on this model.` (`core/src/utils/googleQuotaErrors.ts`, when a quota id contains PerDay/Daily); `Please wait and try again later. To increase your limits, request a quota increase through AI Studio, or switch to another /auth method` (API-key auth, `core/src/utils/errorParsing.ts`; Vertex variant says "through Vertex"); `Possible quota limitations in place or slow response times detected. Switching to the <fallback> model for the rest of this session.` Raw API reason codes: `MODEL_CAPACITY_EXHAUSTED`, `MODEL_CAPACITY_EXCEEDED`, `RATE_LIMIT_EXCEEDED`, `INSUFFICIENT_G1_CREDITS_BALANCE`. Dialog buttons `Switch to <fallbackModel>`.

Logged out / not authenticated:
- Interactive: auth dialog titled `Get started` with `How would you like to authenticate for this project?` (`packages/cli/src/ui/auth/AuthDialog.tsx`); while logging in: `Waiting for authentication...` .
- Non-interactive: `Please set an Auth method in your <settings path> or specify one of the following environment variables before running: GEMINI_API_KEY, GOOGLE_GENAI_USE_VERTEXAI, GOOGLE_GENAI_USE_GCA` (`validateNonInterActiveAuth.ts`).
- Exact text for an expired (not absent) Google OAuth login was not confirmed.

### Antigravity CLI (`agy`)

Only community-pasted strings; no official source for error text found:
- `Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 167h10m34s.` and `Your plan's baseline quota will refresh on July 15, 2026.` (https://discuss.ai.google.dev/t/antigravity-immediately-reports-individual-quota-reached-on-first-use-with-personal-google-account/174254, July 2026; the second sentence is quoted from the first post, the first from a reply; possibly IDE rather than CLI: unconfirmed).
- `Agent execution terminated due to error` with HTTP 429 `RESOURCE_EXHAUSTED` ("Resource has been exhausted (e.g. check quota)") and a panel countdown like `Refreshes in 4 hours, 59 minutes` (https://discuss.ai.google.dev/t/persistent-429-resource-exhausted-for-5-days-despite-5-hour-quota-timer-resetting/182743, Sept 2026, Antigravity IDE or app; CLI applicability unconfirmed).
- Logged-out text: not found. Only the commands `agy auth status` / `agy auth login` / `agy auth logout` (user reports). The official troubleshooting page covers PATH, keyring lock-outs, clipboard and updater locks, not auth expiry.

---

## Items that contradict or sharpen the background brief

- `tandem` is real and relevant but it is not ban-safe on its quota feature: it reads on-disk credentials and polls account endpoints. Use only its session-format knowledge.
- `fuelcheck` is actually `fuelcheck-cli` and, like CodexBar, relies on OAuth tokens; `ai-usage-cli` is the only cross-vendor quota tool found that is local-only.
- `ccusage` has moved to github.com/ccusage/ccusage, is now Rust, and covers Gemini CLI and Antigravity in the main package; it reports spend/tokens, not remaining quota.
- Claude Code gives a first-party, documented quota feed (statusline `rate_limits`) and a documented failure hook (`StopFailure` with `rate_limit` / `authentication_failed`). Codex gives it in rollout files. Gemini and Antigravity give nothing machine-readable and local; for those, rely on screen strings and token logs.
