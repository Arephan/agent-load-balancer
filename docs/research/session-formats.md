# Local session formats, flags and limit strings for the four coding CLIs

Research done on this Mac, 2026-12-02. Versions: Claude Code 2.1.334 (session samples written by 2.1.318 and 2.1.334), codex-cli 0.172.0 (samples from 0.145.0 and 0.172.0), Gemini CLI 0.71.1, Antigravity CLI `agy` 1.5.22.

Method: structure only. All examples below use placeholders ("<text>", 0, "<uuid>") instead of real values. Credential files exist for every CLI (`~/.claude/.credentials.json`, `~/.codex/auth.json`, `~/.gemini/oauth_creds.json`, `~/.gemini/antigravity-cli/mcp_oauth_tokens.json`, `~/.claude/sessions/*.key`, `~/.claude/daemon/control.key`) and were never opened. No prompt was sent to any CLI; only `--help`, `--version` and `help <sub>` were run.

## 1. Where sessions live

| CLI | Location | Naming | Format | Readable? |
|---|---|---|---|---|
| Claude Code | `~/.claude/projects/<slug>/<session-uuid>.jsonl` | slug = cwd with every non-alphanumeric character replaced by `-` (`/Users/x/.foo/bar` becomes `-Users-x--foo-bar`; dots and slashes both give `-`, so it is lossy) | JSONL, one record per line | Yes |
| Codex | `~/.codex/sessions/YYYY/MM/DD/rollout-<YYYY-MM-DDThh-mm-ss>-<thread-uuid>.jsonl` (verified) | thread uuid is a UUIDv7 | JSONL | Yes |
| Gemini CLI | `~/.gemini/tmp/<project-name>/chats/session-<YYYY-MM-DDThh-mm>-<first 8 of sessionId>.jsonl` | `<project-name>` is a short slug from `~/.gemini/projects.json` (path to name map). `projectHash` inside the header is the full SHA-256 hex of the absolute cwd (verified: sha256 of the cwd string matches) | JSONL | Yes |
| agy | `~/.gemini/antigravity-cli/conversations/<conversation-uuid>.db` | uuid | SQLite with protobuf blobs | No (see 1.4) |

### 1.1 Claude Code

Per-project folder holds `<session-uuid>.jsonl`. Beside each session may be a folder `<session-uuid>/` with:

- `subagents/agent-<id>.jsonl` plus `agent-<id>.meta.json` (subagent transcripts; records have `isSidechain: true` and an `agentId`). Meta keys: `agentType`, `isBuiltIn`, `description`, `toolUseId`, `spawnDepth`, `requestShape`, `requestNonInteractive`, `model`, `pickedEffortModel`, `finished`.
- `tool-results/<id>.txt` (large tool outputs spilled to disk).
- A `memory/` folder may sit in the project folder.

Other files under `~/.claude/`: `history.jsonl` (prompt history), `sessions/<pid>.json` (live process registry: `pid, sessionId, cwd, startedAt, version, kind, entrypoint, name, status, updatedAt, ...`), `stats-cache.json` (aggregate usage: `dailyActivity, dailyModelTokens, modelUsage, totalSessions, ...`), `file-history/`, `shell-snapshots/`, `settings.json`.

### 1.2 Codex

- `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` is the rollout log (only 62 present locally; older ones are in `~/.codex/archived_sessions/*.jsonl.zst`).
- `~/.codex/state_5.sqlite` has a `threads` table with columns including `id, rollout_path, created_at, updated_at, source, cwd, title, model, reasoning_effort, tokens_used, git_sha, git_branch, git_origin_url, cli_version, first_user_message, archived, history_mode, name, originator`. This is the index the picker uses.
- `~/.codex/thread_history_1.sqlite` (tables `thread_turns`, `thread_items`, `thread_history_projection_state`, `thread_realtime_items`) is the newer "paginated thread history". `codex migrate-rollouts` converts legacy rollouts. A session may therefore exist in sqlite rather than as a rollout file; the `threads.history_mode` column says which. Not verified which mode new sessions use (sqlite opens failed while Codex was running; only schema names were read).
- Others (names only): `history.jsonl` (keys `session_id, ts, text`), `session_index.jsonl` (keys `id, thread_name, updated_at`), `logs_2.sqlite`, `goals_1.sqlite`, `memories_1.sqlite`, `queue_1.sqlite`, `models_cache.json`, `config.toml`, `AGENTS.md`, `hooks.json`.

### 1.3 Gemini CLI

- `~/.gemini/projects.json`: `{"projects": {"<abs cwd>": "<name>"}}`.
- `~/.gemini/tmp/<name>/chats/session-*.jsonl`, `~/.gemini/tmp/<name>/logs.json` (prompt log: array of `{sessionId, messageId, type, message, timestamp}`), `.project_root`, `tool-outputs/`.
- Settings: `~/.gemini/settings.json`, `state.json`, `trustedFolders.json`, `google_accounts.json`.

### 1.4 agy (Antigravity CLI)

Everything is under `~/.gemini/antigravity-cli/` (a Go binary, 233 MB, `~/.local/bin/agy`). Not under `~/Library/Application Support`.

| Path | What it is |
|---|---|
| `conversations/<uuid>.db` | One SQLite file per conversation (1297 locally). Tables: `trajectory_meta(trajectory_id, cascade_id, trajectory_type, source)`, `steps(idx, step_type, status, has_subtrajectory, metadata, error_details, permissions, task_details, render_info, step_payload, step_format)`, `gen_metadata(idx, data, size)`, `executor_metadata`, `parent_references`, `trajectory_metadata_blob`, `battle_mode_infos`. All content columns are BLOBs; `step_payload` begins with protobuf varint bytes (e.g. `08 0E 20 03 2A ...`). So the native store is **protobuf in SQLite, not readable without the .proto schema**. |
| `brain/<uuid>/.system_generated/logs/transcript.jsonl` and `transcript_full.jsonl` | **Readable JSONL export of the same conversation**, plus `chunks/transcript*/00000000.jsonl`. This is the practical read source. |
| `conversation_summaries.db` | SQLite, table `conversation_summaries(conversation_id, title, preview, step_count, last_modified_time, workspace_uris, status, source, project_id, agent_name, parent_conversation_id, nesting_depth, last_user_input_time, ...)` plus an FTS5 table. Titles, workspace and mtime are plain columns. |
| `history.jsonl` | Prompt history: `{display, timestamp(ms), workspace, type|conversationId}`. |
| `settings.json` | Keys `model` (a display name such as `"Claude Opus 5.5 (Medium)"`), `permissions.allow[]`, `trustedWorkspaces[]`. |
| `presence/<uuid>.lock`, `log/cli-*.log`, `cli.log` symlink, `implicit/*.pb`, `knowledge/`, `jetbox_summaries_proto.pb`, `mcp/` | Misc. A `mcp_oauth_tokens.json` exists (not read). |

`agy conversations list|clean|compact` manage the store (`--help` only was read).

## 2. Record schemas

### 2.1 Claude Code (sample: one 1.1 MB session, 2.1.318)

Counts by top-level `type` in the sample: attachment 58, assistant 43, user 29, api-request 24, api-request-blob 24, session-owner 13, mode 13, last-prompt 12, atis-latch 12, ai-title 11, file-history-snapshot 6, tools-used 5, system 13 (subtypes `turn_duration` 5, `stop_hook_summary` 5, `away_summary` 2, `local_command` 1), queue-operation 4, api-request-shape 2, cost-state 1.

Only `user`, `assistant`, `attachment`, `system` are linked into the conversation chain. The rest are sidecar bookkeeping.

Common envelope on chain records (`user`, `assistant`, `attachment`, `system`):

```json
{
  "parentUuid": "<uuid|null>", "uuid": "<uuid>", "isSidechain": false,
  "type": "user|assistant|attachment|system", "timestamp": "<ISO-8601>",
  "sessionId": "<uuid>", "cwd": "<abs path>", "gitBranch": "<branch>",
  "version": "2.1.318", "entrypoint": "<cli|sdk-...>", "userType": "<external>"
}
```

`parentUuid` makes a singly linked list (a tree when edits or forks happen; first record has null). Order in file is append order; `timestamp` is ISO string.

**User text turn:** envelope plus `message: {role: "user", content: "<text>"}` (content is a string, or an array of `{type:"text",text}` / image blocks), `promptId`, `permissionMode`, `promptSource`, `turnOrigin`, `origin: {kind: "human"}`, `turnPosition: {promptIndex: 0, turnIndex: 0}`.

**Assistant turn.** One API message is split into one record per content block, all sharing the same `message.id`, with `apiBlockIndex` 0,1,2... Each record has:

```json
{
  "type": "assistant", "requestId": "<req_...>", "apiBlockIndex": 0,
  "requestedModel": "<model>", "effort": "<level>", "perTurnEffort": "<level>",
  "message": {
    "id": "msg_<id>", "type": "message", "role": "assistant", "model": "claude-opus-5-5",
    "content": [ <exactly one block> ],
    "stop_reason": "end_turn|tool_use|...", "stop_sequence": null, "usage": { ... }
  }
}
```

Block shapes:

- text: `{"type":"text","text":"<text>"}`
- thinking: `{"type":"thinking","thinking":"<text>","signature":"<opaque>"}`; the record also carries `thinkingDurationMs`, `thinkingDisplay`. The signature is bound to the Claude model, so thinking cannot be replayed to another provider.
- tool call: `{"type":"tool_use","id":"toolu_<id>","name":"Bash","input":{...},"caller":{"type":"direct"}}`

**Tool result** is a `user` record: `message.content = [{"type":"tool_result","tool_use_id":"toolu_<id>","content":"<text>|[blocks]","is_error":false}]`, plus `sourceToolAssistantUUID` (uuid of the assistant record that made the call), `toolUseResult` (structured tool-specific object, for Bash: `stdout, stderr, interrupted, isImage, noOutputExpected`; for Read: `type, file`), `permissionDecision: {decision, source, reasonType}`, `sandboxed`. **Link: `tool_use.id` equals `tool_result.tool_use_id`.**

**Usage** (per API message, not cumulative; duplicated on every block record of the same `message.id`, so dedupe by `message.id`):

`input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`, `cache_creation.ephemeral_5m_input_tokens`, `cache_creation.ephemeral_1h_input_tokens`, `output_tokens_details.thinking_tokens`, `server_tool_use.web_search_requests`, `server_tool_use.web_fetch_requests`, `service_tier`, `inference_geo`, `speed`, `iterations[]` (same token fields per iteration).

`cost-state` record: `totalCostUSD, totalAPIDuration, totalToolDuration, totalLinesAdded, totalLinesRemoved, totalDuration, startTime, modelUsage{<model>:{inputTokens, outputTokens, cacheReadInputTokens, cacheCreationInputTokens, costUSD, thinkingTokens, webSearchRequests,...}}, hasUnknownModelCost`. That is the cumulative one.

Where facts live: cwd, `gitBranch`, `version` on every chain record; model in `assistant.message.model` and `requestedModel`; title in `ai-title.aiTitle`; mode in `mode.mode`; last prompt in `last-prompt.lastPrompt` (with `leafUuid`).

Other record shapes: `attachment` has `attachment: {type: <hook_success|environment|date|model|instructions|skill_listing|deferred_tools_delta|mcp_instructions_delta|queued_command|...>, ...}`. `system` subtype `turn_duration: {durationMs, messageCount}`. `file-history-snapshot: {messageId, snapshot, isSnapshotUpdate}`. `queue-operation: {operation, timestamp, content?}`. `api-request`/`api-request-blob`/`api-request-shape` are request debugging copies (not conversation).

**Limit / API error record.** An `assistant` record that has `isApiErrorMessage: true`. Extra top-level keys:

```json
{
  "isApiErrorMessage": true, "error": "rate_limit|authentication_failed|server_error",
  "apiErrorStatus": 429, "apiErrorType": "rate_limit_error", "apiError": "<text>",
  "apiErrorParams": {"rate_limit_info": {"status": "rejected", "resetsAt": 1794988800,
      "rateLimitType": "seven_day", "overageStatus": "rejected",
      "overageDisabledReason": "org_level_disabled_until", "isUsingOverage": false}},
  "quotaLimits": {"status": "rejected", "resetsAt": 1794988800, "rateLimitType": "seven_day",
      "unifiedRateLimitFallbackAvailable": false, "overageStatus": "rejected",
      "overageDisabledReason": "org_level_disabled_until", "upgradePaths": ["<text>"], "isUsingOverage": false},
  "failedResponseHadNoToolCall": true, "madeBy": "<text>",
  "message": {"model": "<synthetic>", "content": [{"type":"text","text":"<user-facing line>"}], "usage": ...}
}
```

`resetsAt` is epoch **seconds**. Observed `error` values: `rate_limit`, `authentication_failed`, `server_error`. Observed `rateLimitType`: `seven_day` (the code also references `five_hour`). Observed user-facing texts are listed in section 4. Claude does not write a running "percent used" into the session files; only rejection events carry limit data (the approaching-limit warning is UI only).

### 2.2 Codex (samples: 0.145.0 11-29 session with tools; 0.172.0 12-01 session)

Every line: `{"timestamp":"<ISO>","type":"<t>","payload":{...}}`. In 0.172.0 lines also carry `"ordinal": 0` and `"metadata": {...}`.

Counts in the tool-using sample: response_item 176 (reasoning 49, message 41, custom_tool_call 39, custom_tool_call_output 39, function_call 3, function_call_output 3), event_msg 125 (token_count 45, agent_message 23, user_message 3, task_started 3, task_complete 2, turn_aborted 1, thread_settings_applied 2, context_compacted 1, patch_apply_end 1), world_state 8, turn_context 4, session_meta 1, compacted 1. 0.172.0 adds `token_usage_record`, `response_item/additional_tools`, `event_msg/item_completed`.

- `session_meta.payload`: `id, session_id, timestamp, cwd, originator ("codex-tui"), cli_version, source ("cli"), thread_source, model_provider ("openai"), base_instructions{text, provenance}, history_mode, context_window{window_id}, git{commit_hash, branch, repository_url}, runtime_workspace_roots[], account_scoped, creator_user_id, creator_account_id`.
- `turn_context.payload`: `turn_id, root_turn_id, cwd, model, effort, summary, approval_policy ("on-request"), approvals_reviewer, permission_profile{type, file_system, network}, sandbox_policy{type ("workspace-write"), network_access, ...}, collaboration_mode{mode, settings{model, reasoning_effort, developer_instructions}}, multi_agent_version, realtime_active`. **Model, effort and sandbox live here, per turn.**
- `world_state.payload`: `{full, state{agents_md, environments{...cwd, shell...}, permissions, host_skills, ...}}` (injected context snapshot).
- `response_item` payload kinds (these are the OpenAI Responses API items):
  - `message`: `{type:"message", role:"user|developer|assistant", content:[{type:"input_text|output_text", text}], phase?: "commentary|final"}`. Developer messages are injected instructions.
  - `reasoning`: `{type:"reasoning", id, summary:[], encrypted_content:"<opaque>"}`. Reasoning text is encrypted; summaries are usually empty.
  - `custom_tool_call`: `{type, id, status, call_id, name ("exec"), input:"<string>"}`; result `custom_tool_call_output`: `{type, call_id, output: "<text>" | [{type:"input_text",text}|{type:"input_image",image_url,detail}]}`.
  - `function_call`: `{type, id, name, arguments:"<json string>", call_id}`; result `function_call_output`: `{type, call_id, output}`.
  - **Link: `call_id` shared between call and output.** All items carry `internal_chat_message_metadata_passthrough: {turn_id}`.
- `event_msg` (UI-level duplicates and lifecycle): `user_message{message, images[], local_images[], ...}`, `agent_message{message, phase, memory_citation}`, `task_started{turn_id, started_at, model_context_window, collaboration_mode_kind}`, `task_complete{turn_id, last_agent_message, error?, started_at, completed_at, duration_ms, time_to_first_token_ms}`, `turn_aborted{turn_id, reason, ...}`, `patch_apply_end{call_id, turn_id, stdout, stderr, success, changes, status}`, `context_compacted`.
- `compacted.payload`: `{message, replacement_history[], window_id, previous_window_id, first_window_id, window_number}` (replacement_history is an array of Responses items).
- Ordering: file order; `turn_id` groups items; no parent ids.

**Token usage and rate limits.** `event_msg` with `payload.type == "token_count"`:

```json
{"type":"token_count",
 "info":{"total_token_usage":{"input_tokens":0,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":0},
         "last_token_usage":{ "...same fields..." },
         "model_context_window":258400},
 "rate_limits":{"limit_id":"codex","limit_name":null,
   "primary":{"used_percent":91.0,"window_minutes":300,"resets_at":1795983217},
   "secondary":{"used_percent":15.0,"window_minutes":10080,"resets_at":1796483661},
   "credits":{"has_credits":false,"unlimited":false,"balance":"0"},
   "individual_limit":null,"spend_control_reached":null,
   "plan_type":"plus","rate_limit_reached_type":null}}
```

- `total_token_usage` is cumulative for the thread; `last_token_usage` is the last request. `cached_input_tokens` is a subset of `input_tokens`.
- `used_percent` is a percentage 0-100 (float). `window_minutes` 300 = 5-hour window (primary), 10080 = weekly (secondary). `resets_at` is epoch **seconds** (absolute, not a countdown).
- `limit_id` varies; a second snapshot with `limit_id:"premium"` and null windows also appears. `plan_type` seen: `plus`. `rate_limits` may be fully null-windowed in early records.
- Binary-known enum for `rate_limit_reached_type` includes `workspace_owner_credits_depleted`, `workspace_member_credits_depleted`, `workspace_owner_usage_limit_reached`, `workspace_member_usage_limit_reached` (plus a plain "rate limit reached" variant).
- Limit hit shows as `event_msg` `task_complete` / `turn_aborted` with `error: {message: "<text>", codex_error_info: "usage_limit_exceeded"}`. Other observed `codex_error_info` values: `server_overloaded`, `other`. A rejected run produced 116 such records in the local logs.

### 2.3 Gemini CLI (sample: `session-2026-05-23...jsonl`, 12 lines)

Line kinds:

1. Header (first line): `{"sessionId":"<uuid>","projectHash":"<sha256 hex of cwd>","startTime":"<ISO>","lastUpdated":"<ISO>","kind":"main"}`.
2. Updates: `{"$set":{"lastUpdated":"<ISO>"}}` (patch-style lines; later lines may rewrite fields).
3. User message: `{"id":"<uuid>","timestamp":"<ISO>","type":"user","content":[{"text":"<text>"}],"displayContent":[{"text":"<text>"}]}`.
4. Model message: `{"id","timestamp","type":"gemini","content":"<text>","thoughts":[{"subject","description","timestamp"}],"tokens":{"input":0,"output":0,"cached":0,"thoughts":0,"tool":0,"total":0},"model":"gemini-3-flash-preview","toolCalls":[...]}`.
5. Tool call, embedded inside the same gemini message in `toolCalls[]`: `{"id":"<id>","name":"read_file","args":{...},"result":[{"functionResponse":{"id":"<same id>","name":"<name>","response":{"output":"<text>"}|{"error":"<text>"}}}],"status":"success|error","timestamp","resultDisplay":"<text>|object","description","displayName","renderOutputAsMarkdown":true}`. The call and result are stored together; there is no separate result record. Link: `functionResponse.id` equals the call `id`.

Other `type` values seen in gemini source: `info`, `error`, `warning` (none present in the samples). Tokens are per message (not cumulative). `cached` is a subset of `input`. cwd is not stored in plain; only the SHA-256 hash and the folder name. CLI version is not in the file. Git branch is not stored. Thinking is a list of `{subject, description}` summaries (readable, unlike Claude and Codex).

### 2.4 agy readable transcript (`transcript_full.jsonl`)

One record per step: `{"step_index":0,"source":"USER_EXPLICIT|MODEL|SYSTEM","type":"<t>","status":"DONE|RUNNING|ERROR|INVALID","created_at":"<ISO>", ...}`.

Counts over all local transcripts (source/type): MODEL GENERIC 1398 DONE, MODEL PLANNER_RESPONSE 912, USER_EXPLICIT USER_INPUT 409, SYSTEM SYSTEM_MESSAGE 65, MODEL GENERIC RUNNING 57 / ERROR 46 / INVALID 4, SYSTEM CHECKPOINT 6, SYSTEM ERROR_MESSAGE 2.

- `USER_INPUT` and `SYSTEM_*`, `GENERIC`, `CHECKPOINT`: `content: "<text>"` (the short `transcript.jsonl` truncates and adds `truncated_fields: ["content"]`).
- `PLANNER_RESPONSE` (assistant): `input_tokens, cache_read_tokens, output_tokens, thinking:"<text>", tool_calls:[{"name":"<tool>","args":{..., "toolAction":"<text>","toolSummary":"<text>"}}]` and `content` for visible text. Tool names seen use CamelCase args (`CommandLine`, `Cwd`, `AbsolutePath`, `Url`, `query`).
- `GENERIC` steps hold tool outputs. The export has **no explicit call id**; a result is associated by `step_index` order.
- Cwd, model and version are not in the transcript. `conversation_summaries.workspace_uris` has the workspace; `settings.json` has the current model display name. The sample shows tokens per step (not cumulative).

## 3. Resume, model and headless flags

| Need | Claude Code | Codex | Gemini CLI | agy |
|---|---|---|---|---|
| Resume by id | `claude --resume <uuid-or-name>` (`-r`) | `codex resume <SESSION_ID or name> [PROMPT]`; headless: `codex exec resume <ID> [PROMPT]` | `gemini --resume <n or "latest">` (index from `--list-sessions`, per project; not a uuid) ; `--session-file <json>` loads a session from a JSON file | `agy --conversation <id>` (aliases `--resume`, `-r`) |
| Continue latest | `claude -c` / `--continue` | `codex resume --last` (add `--all` to ignore cwd filter, `--include-non-interactive` to include exec runs); `codex exec resume --last` | `gemini --resume latest` | `agy -c` / `--continue` |
| Fork | `--fork-session` with resume | `codex fork [--last|id]` | none | none |
| Choose id at launch | `--session-id <uuid>` | no | `--session-id <uuid>` | no |
| Model | `--model <alias|full name>`; help says aliases such as `fable`, `opus`, `sonnet` ("latest model"); `haiku` is not named in the help text | `-m, --model <MODEL>`; also `-c model="..."`; effort via `-c model_reasoning_effort=...` | `-m, --model`; `--list-models`; bundle shows names `gemini-3-pro-preview`, `gemini-3-flash-preview`, `gemini-3.1-pro-preview`, `gemini-2.5-pro`, `gemini-2.5-flash`, `gemini-2.5-flash-lite`, and routing aliases `auto-gemini-3`, `auto-gemini-2.5` | `--model <name>`; `agy models` lists them (not run). `settings.json` stores a display name like `"Claude Opus 5.5 (Medium)"`. Neon, Carbon, Hydrogen are internal ids (`gemini-4-neon`, `gemini-4-carbon`, `gemini-4-hydrogen-sonar`, plus `claude-opus-5-5` as orchestrator candidates); the help does not say how a user picks them, so presumably by the name `agy models` prints |
| Reasoning effort | `--effort low|medium|high|xhigh|max` | `-c model_reasoning_effort=<..>` | none | `--effort low|medium|high|xhigh|max` |
| Headless | `-p/--print`, `--output-format text|json|stream-json`, `--input-format text|stream-json`, `--include-partial-messages`, `--json-schema`, `--no-session-persistence`, `--permission-prompts host|none` | `codex exec [PROMPT]` (stdin if `-`), `--json` (JSONL events), `-o/--output-last-message <file>`, `--output-schema <file>`, `--ephemeral`, `--skip-git-repo-check` | `-p/--prompt "<text>"` (appended to stdin), `-o/--output-format text|json|stream-json`, `-i/--prompt-interactive` | `-p/--print` (alias `--prompt`), `--output-format text|json|stream-json`, `--input-format text|stream-json`, `--json-schema`, `--print-timeout` |
| Working dir | cwd of the process; `--add-dir <dirs...>`; `-w/--worktree` | `-C, --cd <DIR>`; `--add-dir`; `--worktree` | cwd of process (project = cwd); `--include-directories`; `-w/--worktree` | cwd; `--add-dir`; `--project <id|name>`, `--new-project` |
| Permission / approval | `--permission-mode acceptEdits|auto|bypassPermissions|manual|...`, `--dangerously-skip-permissions`, `--allowedTools`, `--disallowedTools` | `-s/--sandbox read-only|workspace-write|danger-full-access`, `-a/--ask-for-approval on-request|never|...`, `--approve-for-me`, `--dangerously-bypass-approvals-and-sandbox` | `--approval-mode default|auto_edit|yolo|plan`, `-y/--yolo`, `-s/--sandbox`, `--policy` | `--mode accept-edits|auto|plan`, `--dangerously-skip-permissions`, `--sandbox` |
| Extra instructions | `--append-system-prompt[-file]`, `--system-prompt[-file]` | no flag; use `-c developer_instructions="..."` (key seen in rollout `collaboration_mode.settings`) or `AGENTS.md` | `GEMINI.md` files; no CLI flag | `--agent <name>`; no system prompt flag found |
| Misc | `--settings <file|json>`, `--setting-sources`, `--bare`, `-n/--name` | `-c key=value` (any config key), `-p/--profile` | `--extensions` | `--settings <json|file>`, `--remote-agent`, `--effort` |

Subcommands worth noting: `agy usage [--json | --output-format ...]` ("Show account quota usage") and `agy models`; `gemini models`; `codex doctor`, `codex queue` ("Queue a message for an existing session"). `agy usage` is the only first-party quota query among the four that is not tied to a session; it was not run (rule: no model/account calls).

### 3.1 Will Claude `--resume` pick up a foreign file?

Not tested (would require launching a session). From the on-disk layout: `--resume <uuid>` looks up `~/.claude/projects/<slug-of-cwd>/<uuid>.jsonl`; `--session-id <uuid>` pre-chooses the id. A file written there with a valid `parentUuid` chain, `sessionId`, `cwd`, `version`, and alternating user/assistant records should load, but this is inference and must be verified once with a throwaway session. The slug must match the cwd that `claude` is started from. Do not rely on `thinking` blocks (signature) or `isSidechain`. Safer alternative for the load balancer: do not inject a file; start a fresh session and send a handoff prompt (see section 5).

## 4. Limit and login strings baked into the binaries

Binaries: `claude` is a 2.1.334 Mach-O arm64 at `~/.local/share/claude/versions/2.1.334`; `codex` is a Mach-O arm64 at `/opt/homebrew/Caskroom/codex/0.172.0/bin/codex`; `gemini` is a Node bundle `/opt/homebrew/Cellar/gemini-cli/0.71.1/libexec/lib/node_modules/@google/gemini-cli/bundle/*.js`; `agy` is a Go Mach-O at `~/.local/bin/agy`. Strings were extracted with `strings -a` and searched with bounded context. `${...}` marks template fields in the source.

### 4.1 Claude Code

(1) Limit hit (also seen verbatim in session logs):
- `You've hit your monthly spend limit · raise it at https://claude.ai/settings/usage?from=cc_cli_limit` (log form)
- `You've hit your monthly spend limit · your ${limitName} resets ${resetTime}`
- `You've hit your session limit` (5-hour window; code checks `startsWith("You've hit your session limit")` and `startsWith("You've hit your ${windowName}")`, so weekly gives "You've hit your weekly limit" style text)
- `You've hit your monthly limit — raise it below, or it resets next month.`
- `spend limit reached · resets ${Mon D}`
- `Fable limit reached · continuing on ${model} uses usage credits`
- `You've reached your Fable limit`
- `You've used your included Fable usage for this week. Continuing on ${model} uses usage credits`
- `You're out of usage credits` and `Your organization is out of usage credits.`
- `usage limit reached` (substring matched by classifiers) and `Usage limit reached · ${detail}. Workflow paused; waiting agents re-run shortly after the reset`
- `Credit balance is too low` and `Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.`
- `[usage limit recheck] probe refused: the request sleeps on` (auto-continue internals); setting `autoContinueAtUsageLimit` ("Continue automatically at usage limit", default on).
- Reset-time hints: `new messages wait for your usage limit to reset`, `resets in `, `your weekly limit still applies`.

(2) Warning / approaching:
- `Approaching your 5-hour usage limit — Claude will wrap up the current step.`
- `[Usage limit approaching. Checkpoint now: finish the current step, then list up to 3 short bullets of th...` (injected into the model context)
- `of your 5-hour usage limit.` (percent line), `${n}% used`, keys `approaching_percent`, `approaching_notice`.
- `Hide future rate limit reminders` is Codex, not Claude.

(3) Login expired / logged out:
- `Not logged in · Please run /login` (log form), `Not logged in · run /login`
- `Login expired · Please run /login`
- `OAuth token revoked · Please run /login`
- `Login reached its time limit · Please run /login`
- `Failed to authenticate: OAuth session expired and could not be refreshed` (log form)
- `Failed to authenticate: this login reached its time limit and cannot be renewed. Run \`claude auth login\`...`
- `API Error: 401 Invalid API key · Please run /login`
- `Please run /login and sign in with your Claude.ai account (not Console).`
- Non-limit API errors seen in logs: `API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)`, `API Error: Connection lost mid-response...`, `API Error: Your computer went to sleep mid-response...`.

### 4.2 Codex

(1) Limit hit:
- `Usage limit reached. You've reached your usage limit. Increase your limits to continue using codex.` (followed by `Try again at ${time}` / `or try again at `)
- `You're out of credits. Your workspace is out of credits. Add credits to continue using Codex.`
- Error codes `usage_limit_exceeded`, `quota exceeded`, `spend limit exceeded`, `usage not included`, `session budget exceeded`; `rate_limit_reached_type` values listed in 2.2.

(2) Warning:
- `Approaching rate limits` and `Hide future rate limit reminders about switching models` ("(never show again)"); `Consumes usage limits faster` (model picker note); `5-hour limits` / `Weekly limits` panel titles.

(3) Login:
- `Not logged in` (also `not signed in`)
- `token is expired or invalid; sign in again`
- `cached Login token is expired and cannot be refreshed`
- `Token refresh not possible, re-authorization required.`
- `Sign in with ChatGPT to use Codex as part of your paid plan or connect an API key for usage-based billing`

### 4.3 Gemini CLI

(1) Limit hit:
- `Usage limit reached for ${model}.` with a following `Access resets at ${time}.`, then `/stats model for usage details` and `/model to switch models.`
- `You have exhausted your daily quota on this model.` (TerminalQuotaError)
- `Please /auth to upgrade or switch to an API key to continue.`
- Classifiers: reason `QUOTA_EXHAUSTED`, `MODEL_CAPACITY_EXHAUSTED`, regex `/quota will reset after/i`, `/exhausted your capacity|capacity exceeded/i`; HTTP 429 maps to gRPC `RESOURCE_EXHAUSTED`.

(2) Warning / retry:
- `Rate limit reached. Cooling down... Retrying in ${n}s (Attempt ${a}/${max})`
- Dialog choices `Switch to ${fallbackModel}` / `Stop`.
- Free-tier hint: `...dedicated, uninterrupted quota, please set your own Google Cloud project by running: gcloud config set project [PROJECT_ID]`

(3) Login:
- `Failed to sign in. Message: ${msg}`
- `Authentication required` (ACP `-32000`)
- `...please re-authenticate with the correct type` (auth type mismatch)
- MCP: `MCP server '${name}' requires authentication using: /mcp auth ${name}`

### 4.4 agy

(1) Limit hit:
- `You have exhausted your quota on this model.`
- `Usage limit reached` (live voice session)
- `Out of credits` (G1 credits; changelog mentions a spurious variant fixed) and `Your organization's prepaid balance is insufficient. Contact your ad...`

(2) Warning: status line shows quota and execution mode; `/usage` and `/quota` reload remaining quota; `/credits` panel; setting `UseG1Credits` ("Use AI Credits"). No fixed "approaching" sentence found.

(3) Login:
- `User is not logged in, returning empty model config`
- `backend returned empty URL and user is not logged in`
- `... (no userTier or projectID), treating as unauthenticated`
- `authentication failed` (error message key)

Caveat for agy: strings come from a stripped Go binary, so exact sentence boundaries are less certain than for the JS-based CLIs.

## 5. What this means for session translation

**Carry over (all four CLIs can express these):**

| Concept | Claude | Codex | Gemini | agy (read-only) |
|---|---|---|---|---|
| user text | `user.message.content` string/`text` blocks | `response_item/message role=user` `input_text` (plus the duplicate `event_msg/user_message`) | `type:"user"` `content[].text` | `USER_INPUT.content` |
| assistant text | `assistant` record with `text` block | `message role=assistant` `output_text`, `phase` | `type:"gemini"` `content` | `PLANNER_RESPONSE.content` |
| tool call | `tool_use{id,name,input(object)}` | `function_call{call_id,name,arguments(JSON string)}` or `custom_tool_call{call_id,name,input(string)}` | `toolCalls[]{id,name,args}` | `tool_calls[]{name,args}` (no id) |
| tool result | `tool_result{tool_use_id,content,is_error}` | `*_output{call_id,output}` | `toolCalls[].result[].functionResponse` | next `GENERIC` step |
| cwd | each record `cwd` | `session_meta.cwd` + `turn_context.cwd` | folder name / projectHash | `conversation_summaries.workspace_uris` |
| model | `message.model` | `turn_context.model` | `model` per message | settings only |
| tokens | per API message, dedupe by `message.id` | cumulative `total_token_usage` plus `last_token_usage` | per message `tokens` | per step |
| ids and order | `uuid` / `parentUuid`, ISO `timestamp` | file order, `turn_id`, `ordinal`, ISO `timestamp` | `id`, ISO `timestamp` | `step_index` |

**Claude to Codex converter must:**

1. Walk the `parentUuid` chain (not just file order), keep only `user` and `assistant` chain records, drop `attachment`, `system`, `api-request*`, `cost-state`, `mode`, `ai-title`, `last-prompt`, `file-history-snapshot`, `queue-operation`, `session-owner`, `atis-latch`, `tools-used`. Sidechain records (`isSidechain`) belong to subagents; skip or inline as a summary.
2. Merge the per-block assistant records sharing one `message.id` back into one message, ordered by `apiBlockIndex`.
3. Emit Codex lines `session_meta` (new UUIDv7 id, cwd, `cli_version`, `originator`, `source`, `git.branch` from Claude `gitBranch`), a `turn_context` per user turn (model, effort, approval and sandbox policy; these must be chosen, Claude has no equivalent values), then `response_item` items: user text as `message role=user input_text`; assistant text as `message role=assistant output_text`; `tool_use` as `function_call` with `arguments` = `JSON.stringify(input)` and `call_id` = the toolu id; `tool_result` as `function_call_output` with the same `call_id` and string output (flatten block arrays, keep `is_error` as text prefix since Codex output has no error flag).
4. Add the matching `event_msg` `user_message` / `agent_message` rows only if the picker or UI needs them; the model replay uses `response_item` only. Also register the thread in `state_5.sqlite` (`threads` row with `rollout_path`) or the picker will not list it; `codex resume <uuid>` may still find it by file name, which must be tested.
5. Path layout: `~/.codex/sessions/YYYY/MM/DD/rollout-<local timestamp>-<uuid>.jsonl`.

**Cannot be mapped faithfully:**

- Claude `thinking` blocks (signed to the Claude model) and Codex `reasoning` (encrypted) cannot cross providers; drop them. Gemini `thoughts` and agy `thinking` are readable summaries and could be passed as plain text if wanted.
- Tool vocabularies differ (Claude `Bash`/`Read`/`Edit`/`Write`/`Grep`, Codex `exec` and `apply_patch` custom tool, Gemini `read_file`/`glob`/`list_directory`, agy `CommandLine`/`AbsolutePath`). Replaying native tool calls into another CLI is unsafe because the target model sees tool names it does not have. Recommended: convert prior tool activity to plain text summaries in assistant messages, or keep only user turns, final assistant text and a short list of files touched.
- `toolUseResult` structured results, permission decisions, hooks, attachments, skills and MCP listings, prompt-cache accounting, `signature`, `requestId` have no counterpart.
- Gemini has no assigned cwd, git branch or version, and its resume is index-based per project; agy's native store is protobuf, so agy is a read-only source (via the brain transcript) and handoff into agy can only be a fresh `agy -p`/`-i` prompt, not a stored conversation.
- Rate-limit state is not symmetric: Codex writes live percentages and reset epochs into each rollout (`token_count.rate_limits`), which alb can tail for 5-hour and weekly headroom. Claude writes nothing until a request is rejected (`isApiErrorMessage` record with `resetsAt` epoch seconds and `rateLimitType`), so alb must detect Claude limits by that record or by the PTY string. Gemini and agy rely on PTY text or (agy) `agy usage --json`.

**Practical recommendation:** build the translator around a neutral intermediate (ordered turns of user text, assistant text, and optional text summaries of tool activity, plus cwd, branch, model, token counts), write real native sessions only for Claude and Codex (both have plain JSONL and known resume commands), and use a "handoff prompt" (transcript digest plus the last user request, sent via `-p` or typed into the PTY) for Gemini and agy.
