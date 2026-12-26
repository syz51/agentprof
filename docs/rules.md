# Rules and cross-checks

## Rules

| Rule | Severity | Fires when | Threshold flag (default) |
|---|---|---|---|
| `file-reread` | warn | One range of a file is read again: after a first read, at least N − 1 more reads repeat a range already read. A range is the whole file, or lines a–b, or a Claude `Read` offset/limit/pages (or Antigravity `read_file`/`view_file` `ByteOffset`) that is not a line range. `sed -n 'a,bp'` reads lines a–b; Antigravity `read_file`/`view_file` (`StartLine`/`EndLine` or `offset`/`limit`) and Claude `Read` with a numeric limit read lines offset (default 1) to offset + limit − 1, so they key alike. `cat` and `nl` read the whole file, and any other Codex read command repeats only when identical. An Antigravity `run_command` or Claude `Bash` call is a read when its command is one simple `cat FILE`, `nl [-ba] FILE` or `sed -n 'a,bp' FILE` with literal words, optionally after exactly one `cd DIR &&` with a literal DIR and no options. Any other pipe, `&&`, `\|\|`, `;`, `&`, redirect, subshell, `$`, glob or `~` makes it no read. DIR is resolved against the working directory recorded with the call, and a relative FILE against DIR (or that working directory without a `cd`), so the call keys like a file-read tool call of the same file. Reads of different ranges are not rereads. | `--reread-min` (5) |
| `repeated-command` | warn | One identical shell command runs at least N times. | `--repeat-cmd-min` (4) |
| `large-tool-output` | warn | A tool result returns at least N characters. | `--large-output-chars` (100000) |
| `tool-error-streak` | warn | At least N consecutive tool results are errors. | `--error-streak-min` (4) |
| `web-fetch-failure` | warn if blocked (403, 418, 429, `cloudflare-challenge`), else info | A host has failed web requests. One finding per host. | none |
| `sleep-poll-loop` | warn | Sleep commands plus polling calls (`wait`, `*.wait`, `wait_agent`, `*sleep`, and Antigravity `task_status`, `command_status`, `Run manage_task`, or `manage_task` with `Action` `status`/`list`) number at least N. | `--sleep-min` (5) |
| `low-cache-read-ratio` | warn | Cache reads / prompt tokens is below R, in a session with at least M prompt tokens. | `--cache-read-min-ratio` (0.5), `--cache-min-prompt-tokens` (1000000) |
| `cache-churn` | warn | Cache writes / (writes + reads) is at least R, in a session with at least M prompt tokens. | `--cache-churn-ratio` (0.25) |
| `frequent-compaction` | warn | At least N compactions. | `--compactions-min` (3) |
| `near-context-window` | warn | A request's prompt is at least R × the context window. It cannot fire for models with a 1,000,000-token window, such as Claude Opus 5.5: Claude Code compacts the context long before the prompt reaches 0.9 × 1M. Claude transcripts record each compaction's `preTokens`, but not the threshold that triggered it. For context pressure in those sessions, use `frequent-compaction` or the session field `max_prompt_tokens` (`rule: session.max_prompt_tokens` in lab). | `--context-ratio` (0.9) |
| `long-context-tier` | warn | At least a share S of a session's priced requests had prompts over the model's long-context threshold (for example 272k tokens for gpt-6.1-sol), so they were priced at the higher tier. Reports the surcharge. | `--long-context-share` (0.1) |
| `long-idle-gap` | info | No record for at least N minutes inside a session. | `--idle-gap-minutes` (30) |
| `rate-limit-saturation` | warn | A usage window was at or above 100 %, a limit was reached, or a request was refused for a limit. | none |
| `api-error` | warn | API errors other than usage limits. | none |
| `turn-aborted` | info | Turns were interrupted or aborted. | none |
| `inherited-counter` | info | A forked Codex thread's counter started from its base thread's usage. The inherited part is excluded. | none |
| `history-gap` | warn | A Codex thread that was not forked has a counter that starts above zero: its own usage in records that are missing or unreadable. Those tokens are excluded, so the thread's totals are a lower bound. | none |
| `fork-baseline` | **error** if the fork's first counter repeats a counter of its base thread (the first request would be the base thread's, counted twice); warn if the starting counter matches no counter of the base thread | Forked Codex threads are checked against their base thread's counters when both are in the scan; `coverage.codex.fork_baselines` counts `verified`, `zero_base`, `parent_unavailable`, `replayed` and `mismatched`. | none |
| `counter-unparseable` | warn | A Codex `token_count` event did not parse. Later counters still cover its tokens; if it came before the first readable counter, its tokens end up in `untracked_tokens`. | none |
| `transcript-damaged` | warn | A transcript could not be read to the end (Codex `damaged`), or the recorded newest Codex segment is missing while earlier ones exist (`incomplete`). The thread's tokens are unknown. | none |
| `counter-decrease` | **error** | A Codex cumulative counter decreased, so the session's tokens are unreliable. | none |
| `usage-conflict` | warn | One Claude request appears with different usage on different lines. The line with the largest output is kept. | none |
| `transcript-missing` | warn | A Codex rollout file no longer exists. | none |
| `run-failed` | warn | T3 runs failed. | none |
| `run-interrupted` | info | T3 runs were interrupted, cancelled or rolled back. | none |
| `t3-unlinked` | info | A T3 thread links to no native session. The message and `data.cause` give the cause: `native-session-not-found` (T3 names a session, in `data.unresolved_links`, that the scan did not find), `no-runs-no-reference` (the thread has no run and names no session) or `no-reference` (the thread has runs, names no thread or agent, and no turn reference matched; unmatched turn ids are not listed). | none |
| `subagent-fanout` | info | A session has at least N direct child sessions (including Antigravity `invoke_subagent` and `run_workflow` children, Claude subagents, and Codex spawned threads). A Claude subagent started by another subagent is that subagent's child (`coverage.claude.subagent_parent_nested`), not the session's. | `--fanout-min` (5) |
| `subagent-token-share` | info | The share of a source's tokens spent in subagents. Always reported, once per source. | none |

## `scan.json` cross-checks

| Check | Compares | Expected result |
|---|---|---|
| `claude_dedup` | Naive per-line usage sums vs the deduplicated totals. | The inflation factor per class that naive counting would cause. Usage conflicts and cross-file duplicates are counted. |
| `codex_tokens_used` | Each thread's last cumulative counter vs `threads.tokens_used`. Damaged and incomplete threads are not compared. | `tokens_used_equals_last_counter` for every compared thread, and `sum_own_total + sum_inherited_at_start + sum_untracked_at_start = sum_last_counter_total + sum_rewound` (`sum_rewound`: tokens of rolled-back requests, see [Limitations](../README.md#limitations)). `tokens_used_overcount_factor` is `tokens_used` vs own usage. |
| `t3_runs` | Parsed run counts by run provider and status vs a direct SQL `GROUP BY`. | `equal: true`. |
