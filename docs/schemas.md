# Output schemas and semantics

## `rf.session/1`

One JSON object per line. The fields:

| Field | Type | Meaning |
|---|---|---|
| `schema` | string | `"rf.session/1"` |
| `source` | string | `antigravity`, `claude`, `codex` or `t3` |
| `id` | string | Antigravity conversation UUID (or headless ACP `session_id` / `run_id`). Claude session id; a subagent is `<parent>/agent-<id>`. Codex thread id. T3 thread id. `source:id` is unique. |
| `role` | string | `main` or `subagent` |
| `spawn` | object or null | `mechanism`: `antigravity-subagent`, `antigravity-workflow`, `claude-task`, `codex-spawn`, `t3-delegate` or `provider-native` (a T3 mirror of a native subagent). Also `agent_type` and `depth`. |
| `parent_id` | string or null | Parent session in the same source. |
| `t3_thread_id`, `t3_link` | string or null | The T3 thread that links to this native session, and the link basis. |
| `match_basis` | string | See [Selection](configuration.md#selection). |
| `cwd` | string or null | Working directory, with the home directory shown as `~`. |
| `title` | string or null | Only with `--include-titles`. |
| `client` | string or null | Antigravity/ACP cockpit entrypoint (`antigravity-cli`, `agent-board`, `orca`, `t3-code`, `antigravity-acp`, `antigravity`), Claude `entrypoint`, or Codex `originator`. |
| `start`, `end` | RFC 3339 or null | First and last record. |
| `wall_ms` | integer or null | `end - start`. Null when either is unknown. |
| `active_ms` | integer or null | See [Time](#time). |
| `active_basis` | string | How `active_ms` was computed. |
| `turns`, `open_turns` | integer or null, integer | User turns (null when the record has no turn events), and turns still open at the end of the record. |
| `total` | Acc or null | Tokens and cost. Null when the source has no per-request data. |
| `token_basis` | string | How `total` was computed. |
| `by_model`, `by_effort`, `by_day` | map of Acc | Disjoint partitions of `total`. `by_day` uses the configured time zone. |
| `by_step` | map of StepStat, absent when empty | Disjoint partition of `total` by step kind (first tool name of the request, `"(no-tool)"` for a request with no tool call, or `"(checkpoint)"` for an Antigravity `CHECKPOINT` call). Each entry has `requests`, `tool_requests`, `single_tool_requests`, `single_tool_ratio` (`single_tool_requests / tool_requests`, null when `tool_requests` is 0), `tokens`, `usd`, `priced_usd`, `unpriced_requests`, and `caused_cache_write_tokens` (the cache-write tokens of the immediately following request when no compaction intervened; the session's first request is session start, and a post-compaction request's write is recorded on the compaction event). Populated for Claude and native Antigravity transcripts. |
| `tool_batching` | object, absent when unknown | Session-level tool-call batching across model requests: `tool_requests`, `single_tool_requests`, `single_tool_ratio` (`single_tool_requests / tool_requests`, null when `tool_requests` is 0). Populated for Claude and native Antigravity transcripts with requests. |
| `turns_by_trigger` | map of TurnTriggerStat, absent when empty | Turns (and their attributed `requests`, `tokens`, `usd`, `priced_usd`, `unpriced_requests`) by trigger kind across Claude, Antigravity, and Codex: `first_prompt` (turn 1, including an Antigravity subagent's initial `SYSTEM_MESSAGE` or a prompt-less Codex turn 1), `user_prompt`, `background_task` (Claude/Codex `<task-notification>`, or Antigravity reactive `SYSTEM_MESSAGE` `[Message]` with `Task id "…" finished`, `Background command is still running`, or non-scheduled `sender=…/task-…`), `monitor_event` (Claude/Codex `<task-notification>` containing `Monitor event` or `<task-type>monitor</task-type>`, or Antigravity reactive `SYSTEM_MESSAGE` from a tracked `schedule` task or with timer/monitor markers), `subagent_message` (Antigravity reactive `SYSTEM_MESSAGE` `[Message]` from a subagent/peer conversation UUID), `wake_up_hook` (`Stop hook feedback:`, `Stop hook blocked termination:`, `Wake-up hook:`, `[Wake-up…`, or `board … away from it`), `system_message` (other reactive Antigravity `SYSTEM_MESSAGE` wakeups), and `unknown` (prompt-less turns after turn 1, resumed activity, or pre-`task_started` Codex requests). Mid-turn Antigravity `SYSTEM_MESSAGE`s piggybacked inside an active tool loop and `SYSTEM_SDK` hook injections do not open a new turn. Codex classifies each `task_started` turn from its non-bootstrap user message (`response_item` `message` with `role: "user"`, `event_msg` `user_message`, or `item_completed` `UserMessage`, ignoring injected `# AGENTS.md` and `<...>` system blocks) and clears `turns_by_trigger` when a rollout is `damaged` or `incomplete`. |
| `cache_busts` | object, absent when unknown | Antigravity native transcript per-call uncached-input diagnostics (where `cache_write` is always 0): `spike_threshold_tokens` (20,000), `idle_gap_secs` (90), `spikes` (requests after call 1 with `input > 20,000`), `spike_tokens`, `idle_evictions` (subset of spikes with ≥ 90 s since the previous request), `idle_eviction_tokens`, and `max_uncached_input_after_first`. |
| `db_tokens_used` | integer or null | Codex `threads.tokens_used`. Shown for comparison; never added to totals. |
| `inherited_tokens` | integer or null | Codex: the counter value a forked thread started from, its base thread's usage. Excluded from `total`. |
| `untracked_tokens` | integer or null | Codex: the counter value a thread that was not forked started from, its own usage in records that are missing or unreadable. Excluded from `total`, which is then a lower bound; see `history-gap`. |
| `max_prompt_tokens`, `context_window` | integer or null | Largest single-request prompt, and the model's window. |
| `tools` | map of ToolStat | Per tool name: `calls`, `results`, `errors`, `latency_ms_total`, `latency_ms_max`, `result_chars_total`, `result_chars_max`. |
| `reads` | object, absent when unknown | File reads that `file-reread` recognises: `calls`, and `result_chars` of their results. Antigravity: `read_file`, `view_file` (and `Read` in ACP/turn-items) plus `run_command` calls that are simple file reads. Claude: every `Read` call and each `Bash` call that is a read, with the characters of its tool result text. Codex: each `CommandExecution` with a parsed read of a file, with the characters of its recorded `aggregated_output`. That is the whole command's output, and Codex keeps at most 64 KiB of it. A Codex rollout in the legacy history mode keeps no `CommandExecution` items, so it shows no reads, as in `file-reread`. Lab can measure it as `rule: session.reads.result_chars`. Absent for T3 threads, Codex threads whose rollout is missing, and scans written before agentprof recorded it. |
| `archive` | object, absent when unknown | Archive lookups; see [Archive lookups](#archive-lookups). `searches`, `opens`, `related`, `no_hit_searches` (integers), and `greps`, `reads` (integers) and `search_share`, `grep_share` (numbers), which are null when the scan has no archive root. Absent as `reads` is. |
| `error_basis` | string | What counts as a tool error for this source. An archive query (`lab search` or `lab archive find`) that exits 1 found nothing: it is not a tool error and not a failed operation. |
| `operations` | map of OpStat | Codex `item_completed` kinds: `count`, `failed`, `duration_ms_total`, `duration_ms_max`. |
| `web` | map | Host, then status, then count. A status is an HTTP code or a failure class: `dns`, `connect-refused`, `connection-reset`, `timeout`, `tls`, `cloudflare-challenge`, `error-other`, `ok` (a successful Claude web search, under host `(web-search)`), `ok-no-status` (Claude: fetched, no code recorded) or `no-status` (Codex page open, no code recorded). |
| `compactions` | object | `count`, `auto`, `manual`, `unknown`, plus `events` (absent when empty): per-compaction `{trigger, pre_tokens, post_tokens, next_request_cache_write_tokens}` for Claude `compact_boundary` records (`next_request_cache_write_tokens` is the total cache write of the first request after the compaction, or null when no request followed). |
| `aborts` | integer | Interrupted or aborted turns. |
| `api_errors` | map | API error kind, then count. |
| `rate_limits` | object | `observations`, `max_used_percent`, `saturated_observations` (≥ 100 %), `limit_reached_observations`, `limit_errors` (refused Claude requests), `limit_types` |
| `cost` | object | `usd` (null if any request is unpriced), `priced_usd`, `unpriced_requests`, `unpriced_models`, `server_tool_usd`, `basis` |
| `billing` | object | `mode`: `subscription`, `api`, `passthrough` (Claude: the router left the run's settings alone) or `unknown`. Also `basis` and `plan_type` (Codex rollout `plan_type`, or Antigravity `--antigravity-plan` / `[agentprof] antigravity_plan`). See [Billing mode](configuration.md#billing-mode). |
| `claude_code_cost_usd` | number or null | Claude Code's own cost counter. Reported, never used. |
| `transcript` | object or null | `path` (Codex/ACP: the newest segment), `status` (`present`, `zstd`, `missing`; Antigravity also `turn-items` when `transcript.jsonl` rotated and activity was reconstructed from T3 `orchestration_v2_projection_turn_items`; Codex also `damaged` or `incomplete`, when the recorded newest segment is missing but earlier ones exist), `lines`, `bad_lines`, `inherited_lines`; `segments` (Codex and multi-segment resumed ACP runs: every segment file read, oldest first, when there are several or the recorded newest Codex segment is missing) and `error` (the read error of a damaged transcript). |
| `t3` | object or null | T3 threads only. `project_id`, `provider`, `runs_by_status`, `runs_by_model`, `runs_by_effort`, `runs_by_provider` (the run's own provider, then status), `archived`, `deleted`, `linked` (`<source>:<id>`), `link_basis`, `unresolved_links`. |
| `notes` | array of string | Caveats specific to this session, such as an assumed service tier. |

An **Acc** is `{requests, tokens, priced_usd, unpriced_requests, long_context_requests, long_context_usd}`. The last two count the priced requests whose prompt exceeded the model's long-context threshold, and what that tier added over the standard rates (already included in `priced_usd`). A scan written before they existed lacks them; `report` then says long-context use was not recorded instead of showing zero, and `long-context-tier` does not fire.

**Tokens** has seven fields:

- `input`: uncached input.
- `cache_write_5m`, `cache_write_1h` and `cache_write_unknown`: cache writes by TTL.
- `cache_read`.
- `output`.
- `reasoning`.

The classes `input`, the three cache writes, `cache_read` and `output` are disjoint, and their sum is the total. `reasoning` is a subset of `output`, never an extra class. Codex `input_tokens` includes cached input, so agentprof records `input = input_tokens − cached_input_tokens`.

## Archive lookups

`archive` measures whether agents use the archive's search tools or grep the archive. It is not a finding rule: it writes no finding.

**Archive root.** Nothing is built in. The roots come from the first of these that is set:

1. `--archive-root DIR`, which can repeat.
2. `[agentprof] archive_roots`, a list.
3. The directory of `[lab.archive] start` in `research.toml`. A project that uses lab's archive needs no agentprof setting.

A root is absolute, or relative to the project root. A session that started outside the project root (a git worktree of the project) also matches a relative root under the directory it started in and under each directory above that one. Paths in `scan.json` show the home directory as `~`. `scan.json` records the roots and their origin in `archive.roots` and `archive.roots_basis`, with the totals over all sessions. Without a root, `greps`, `reads`, `search_share` and `grep_share` are null.

| Field | Counts |
|---|---|
| `searches` | Shell commands `lab search`, `lab open`, `lab related` and `lab archive find`, and calls of tools named `archive_search`, `archive_open` or `archive_related` (the name after the last `__` or `.`, so any MCP server prefix matches). A command with `--help` or `-h` is not counted. |
| `opens` | The `lab open` and `archive_open` calls among `searches`. |
| `related` | The `lab related` and `archive_related` calls among `searches`. |
| `no_hit_searches` | `lab search` and `lab archive find` commands that exited 1. The query must be the only command of the shell call apart from `cd` and `NAME=value` before it, so that the exit status is its own; a `cd` that fails with status 1 is then misread as no hit. Behind a pipe such as `\| head` the status is lost and nothing is counted. For Claude, the result text must start with `Exit code 1`. |
| `greps` | Shell commands `grep`, `egrep`, `fgrep`, `rg`, `ag` and `git grep` with a path operand under a root, Antigravity `grep_search` calls whose `SearchPath`/`path` is under a root, and Claude `Grep` calls whose `path` (default: the working directory) is under a root. Without a path operand, `rg`, `ag`, `git grep` and `grep -r` count when the working directory is under a root and the command does not read a pipe. A path above the root, such as `docs` for the root `docs/research`, is not counted. |
| `reads` | The file reads of the `reads` field whose file is under a root. |
| `search_share` | `searches / (searches + greps)`. Null when both are 0. |
| `grep_share` | `greps / (searches + greps)`, which is 1 − `search_share`. Null when both are 0. |

Each shell command counts once, so one `Bash` call with three greps counts three. Shell commands are read without running them: agentprof splits a command line at `;`, `&&`, `||`, `|`, `&`, newlines and parentheses, follows `cd DIR` and `NAME=value` with literal values, and skips here-document bodies, quoted text, comments and redirect targets. The first operand of a grep is its pattern unless `-e` or `-f` gives one. It does not expand globs, `~`, command substitutions or loop variables, and it does not see commands inside `xargs`, `find -exec` or `sh -c`, or behind a runner such as `uv run`, `timeout` or `sudo`. Of lab's options before the subcommand it knows `--config FILE`. `--help`, `--version`, `rg --files` and `rg --type-list` are not greps. Claude commands resolve against the working directory recorded with the call, Codex commands against the thread's working directory.

Lab reads these as lesson metrics: `agentprof:session.archive.searches`, `agentprof:session.archive.greps`, `agentprof:session.archive.reads`, `agentprof:session.archive.search_share`, `agentprof:session.archive.grep_share`, `agentprof:session.archive.no_hit_searches`, `agentprof:session.archive.opens` and `agentprof:session.archive.related`. A null value leaves the session out, so the two shares cover only sessions with at least one lookup. Lab treats a lower value of a session field as better, so a lesson that should raise the use of search measures `grep_share` or `greps`, not `search_share`.

## Antigravity transcripts, ACP, and `run_workflow` attribution

Antigravity sessions come from three transcript forms, preferred in this order for any given conversation/session id:

1. **Native brain transcripts (`<brain>/<uuid>/.system_generated/logs/transcript.jsonl`)** — discovered from standalone `agy` CLI (`~/.gemini/antigravity-cli/brain`), Orca (`~/Library/Application Support/orca/agy-sessions/*/brain`), T3 Code (`~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain`), or custom `cockpit-paths.toml` / `--antigravity-dir` roots. Sibling `conversation_summaries.db` supplies `title`, `workspace_uris`, `parent_conversation_id`/`spawner_conversation_id`, and `nesting_depth` when present. Usage is counted per request from `PLANNER_RESPONSE` and `CHECKPOINT` records (`input_tokens`, `cache_read_tokens`, `output_tokens`).
2. **Headless ACP JSON-RPC transcripts (`$BOARD_HOME/state/transcripts/**/*.jsonl`)** — parsed when no native brain transcript exists for the same `session_id`. Resumed `session/load` runs sharing a `session_id` are combined into one session (`transcript.segments`). Tool calls (`tool_call` / `tool_call_update`), archive lookups, reads, and errors are tracked directly; `turns_by_trigger` classifies each `session/prompt` from `params.prompt` text (block array or string) and attributes matching `result.usage` tokens and cost to that turn's trigger; tokens come from per-turn `session/prompt` `result.usage` (`inputTokens`, `cachedWriteTokens` mapped to `cache_write_unknown`, `cachedReadTokens`, `outputTokens`, `thoughtTokens` mapped to `reasoning`), while `max_prompt_tokens` and `context_window` come from `usage_update` events so multi-request turn aggregates never falsely trigger `near-context-window` or long-context pricing tiers.
3. **T3 turn-items fallback (`transcript.status = "turn-items"`)** — when a brain transcript linked from T3 rotated off disk, tool calls, commands, reads, archive lookups, compactions, errors, and timing are reconstructed from T3 `orchestration_v2_projection_turn_items`; `user_message` rows with a present `idleCompaction` field are excluded from `turns`, active intervals, and `turns_by_trigger`, while remaining `user_message` items are classified in `turns_by_trigger` from turn order, T3 metadata (`scheduledTaskId` → `monitor_event`, `senderThreadId`/`linkedSender` → `subagent_message`, non-`"user"` `createdBy` falling back to `system_message`), and prompt text (with prompt-less activity turns recorded as `unknown`); token counts remain unknown.

### `invoke_subagent` and `run_workflow` child attribution

Parent Antigravity transcripts recursively discover child conversations via breadth-first search (BFS), emitting each child with `role = "subagent"`, `parent_id`, `spawn.depth` (`parent_depth + 1`), `match_basis = "parent"`, and inherited `cwd` (and retroactively linking children that were eagerly seeded as `main` by `cwd`):

- **`invoke_subagent`** (`spawn.mechanism = "antigravity-subagent"`): extracts `"conversationId"` from the tool result and `spawn.agent_type` from `TypeName`/`Role`.
- **`run_workflow`** (`spawn.mechanism = "antigravity-workflow"`): extracts child UUIDs and `agent_type` from `- [agent:<type>] <role>: <status> (<uuid>)` lines (stopping at any top-level `Output:` header so script stdout cannot inject bogus children) across three locations:
  1. Inline `run_workflow` tool results (native `GENERIC` results and ACP `tool_call_update` outputs).
  2. Companion `.system_generated/tasks/<task>.log` files for backgrounded workflows (including killed, failed, or timed-out runs), strictly scoped to the parent conversation's own `.system_generated/tasks/` directory.
  3. Companion `.system_generated/steps/<step>/output.txt` files referenced by tool-output truncation headers or background-task completion `SYSTEM_MESSAGE`s for tracked workflow tasks.

Child sessions inherit `run_workflow`'s `Cwd` argument when set, else the parent's `cwd`, and nested `invoke_subagent` / `run_workflow` calls inside child transcripts are followed recursively.

## Time

- **Wall time** is first record to last record. For T3, it is first run start to last run end. A T3 thread without runs has unknown wall time.
- **Active time** is model-working time:
  - **Antigravity:** over turns, the time from `USER_INPUT` or a reactive-wakeup `SYSTEM_MESSAGE` (arriving after a completed no-tool `PLANNER_RESPONSE`, excluding `SYSTEM_SDK` hook injections; or the initial `SYSTEM_MESSAGE` / `PLANNER_RESPONSE` for subagents) to the turn's last `PLANNER_RESPONSE`, `GENERIC` tool result or `CHECKPOINT`. Mid-turn `SYSTEM_MESSAGE`s arriving inside an active tool loop stay within the in-progress turn, while idle gaps between a completed no-tool `PLANNER_RESPONSE` and a reactive `SYSTEM_MESSAGE` wakeup are excluded from `active_ms`. For headless ACP transcripts, the sum over turns of `session/prompt` result or last `session/update` minus `session/prompt`. When `transcript.jsonl` rotated, reconstructed from T3 `orchestration_v2_projection_turn_items` timestamps.
  - **Claude:** over turns, the time from the prompt to the turn's last assistant record, tool result or interruption. Meta lines (hook output) and system records (local commands, hooks, compaction) do not extend a turn.
  - **Codex:** the sum of `duration_ms` from `task_complete` and `turn_aborted`. A turn without an end event counts up to its last record.
  - **T3:** the sum over runs of `completedAt − startedAt`.
- Active time and turns are null, not 0, when the record has no turn events or no timed turn. The unions in `scan.json` leave those sessions out and count them under `sessions_with_unknown_active_time`.
- Summing active time over sessions counts parallel subagents twice. `scan.json` `active_union_ms` therefore also gives the length of the union of the intervals: per source (`by_source`), all native sources (`native_sources`), Claude plus Codex (`claude_and_codex`), and all sources (`all_sources`).

## Cost

Cost is an **API-equivalent estimate**: what the counted tokens would cost at the list prices in `pricing.toml` (see [Pricing](configuration.md#pricing)). It is not what was billed. A subscription session costs its plan fee. Requests are priced individually, including long-context tiers. The tier follows the request's own prompt: for Claude, the request's prompt; for Codex, the event's `last_token_usage.input_tokens`. A Codex counter increment can span several requests (it then differs from `last_token_usage`); it is priced at the tier of the last of them, the only one whose size is known. `coverage.codex.multi_request_increments` counts such increments, and `multi_request_increments_tier_differs` those whose summed prompt would have crossed the threshold differently. A request is unpriced, so the session's `cost.usd` is null, in these cases:

- The model has no price row.
- Claude reports a non-standard `speed` or `service_tier`.
- Claude reports an `inference_geo` other than global or `us`. US-only inference costs 1.1×.
- A cache write has an unknown TTL.
- Codex reports a service tier other than `default`.
- An Antigravity ACP turn reports non-zero `cachedWriteTokens` (mapped to `cache_write_unknown`, since no cache-write TTL or rate is priced for Google Gemini rows).

Active Google Gemini / Antigravity models (`gemini-4-carbon`, `gemini-4-neon`, `gemini-helium`, `gemini-4-hydrogen`) are priced at the official Google Gemini API standard paid-tier list prices in `pricing.toml` (flat across their unified 1,048,576-token context window, with thinking tokens billed as output). Trailing effort suffixes (`-minimal`, `-low`, `-medium`, `-high`, `-xhigh`) are stripped before lookup. Subscription-covered Antigravity runs still report this API-equivalent estimate while `billing.mode` records `subscription` when configured via `--antigravity-billing` or `[agentprof] antigravity_billing`.

`scan.json` `cost` counts them over the whole scan: `requests`, `unpriced_requests`, `unpriced_sessions` and `unpriced_requests_by_model`. When any request is unpriced, the text summary of `scan` prints the same counts in an `unpriced:` line.

When Codex records no tier, standard is assumed and a note says so.

For Claude Code sessions, the summary call of a compaction is not written to the transcript and is therefore not counted or priced; Claude sessions' `cost.basis` states this explicitly.

## T3 linkage

Each T3 thread is linked to the native sessions it drove. The link bases, from strongest to weakest:

1. `thread-ref`: the provider thread reference (including Antigravity `nativeThreadRef.nativeId`).
2. `agent-ref`: the provider-native subagent id. For Claude it comes from the thread id or the `forkedFrom` node of a `thread:subagent:<hash>` child thread (`node:provider:claudeAgent:native-item:task%3A<agent id>`). For Antigravity it comes from `:transcript:<uuid>` in the subagent thread's `orchestration_v2_projection_turn_items` (and parent transcripts' `invoke_subagent` `conversationId`s and `run_workflow` task logs / outputs).
3. `turn-ref`: provider turn ids matched against Codex turn ids or Claude message uuids.
4. `turn-items`: an Antigravity thread whose `transcript.jsonl` was rotated off disk, reconstructed from T3 `orchestration_v2_projection_turn_items` (tools, commands, reads, archive lookups, compactions, errors, `turns_by_trigger`, and timing; token counts remain unknown).

T3 threads carry no tokens, so linking never adds tokens. `coverage.t3` reports linked and unlinked threads, and native sessions with and without a T3 thread.

## `rf.finding/1`

```json
{"schema":"rf.finding/1","tool":"agentprof","rule":"file-reread","severity":"warn",
 "subject":"claude:<session-id>","message":"3 file(s) were read at least 5 times; ...",
 "evidence":[{"path":"~/.claude/projects/<dir>/<session>.jsonl","locator":"line 812"}],
 "data":{"max_reads":9},"at":"2026-11-07T00:00:00Z"}
```

`subject` is `source:id`, or `project:<source>` for project-level findings. `evidence.path` shows the home directory as `~`; for a Codex thread read from several segments, it names the segment holding the line and the line number within it. Findings never contain file contents. Commands appear only as a hash plus the program name.
