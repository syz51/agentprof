# Configuration and CLI reference

## `agentprof scan`

```sh
# Profile every session for the project (and its git worktrees under configured
# worktree_roots) using automatic cockpit-paths.toml / sovereign default discovery.
agentprof scan --project ~/code/thesis --out ./profile

# Tag Antigravity sessions as subscription-billed, print findings as JSON Lines,
# and tighten two rules.
agentprof scan --project ~/code/thesis --out ./profile \
  --antigravity-billing subscription --antigravity-plan google-ai-ultra \
  --format jsonl --reread-min 3 --idle-gap-minutes 20

# Override discovery with a single Antigravity root or copied inputs elsewhere.
agentprof scan --project /work/thesis --out ./profile \
  --antigravity-dir ./copy/agy-brain --t3-db ./copy/statev2.sqlite \
  --claude-dir ./copy/claude-projects --codex-db ./copy/state_5.sqlite \
  --billing-log ./copy/decisions.jsonl
```

`scan` writes three files to `--out`:

| File | Content |
|---|---|
| `sessions.jsonl` | One `rf.session/1` record per session, sorted by source and id. |
| `findings.jsonl` | One `rf.finding/1` record per finding. |
| `scan.json` | `agentprof.scan/1`: inputs, coverage, cross-checks, active-time unions, thresholds, the pricing used and the count of unpriced requests. |

`scan` writes all three files to hidden temporary names in `--out` first, then renames them into place, `scan.json` last. A scan that stops while writing leaves the previous scan's files whole. A process killed during the write can leave a hidden `.<file>.<pid>.tmp` file, which is safe to delete. `report` refuses files whose session or finding counts differ from those in `scan.json`, since such files come from different scans.

Stdout gets a short text summary. With `--format jsonl`, it gets the findings instead.

### Flags

| Flag | Default |
|---|---|
| `--project` | The directory of `research.toml`. Relative paths resolve against the cwd; `.` and `..` are removed, symlinks are kept. |
| `--out` | `[agentprof] out`. One of the two is required. |
| `--config` | Searches upwards from the cwd for `research.toml`. |
| `--cockpit-paths` | `~/.config/agents/cockpit-paths.toml` (or `COCKPIT_PATHS_CONFIG`), merged with optional host overlay `~/.local/state/agents/cockpit-paths.local.toml` (`COCKPIT_PATHS_LOCAL`). When an explicit path or `COCKPIT_PATHS_CONFIG` is set, the default overlay is skipped unless `COCKPIT_PATHS_LOCAL` is also set. When the default file is absent, falls back cleanly to standalone CLI, headless `agent-board` ACP, Orca, and optional T3 defaults. See [Discovery and `cockpit-paths.toml`](#discovery-and-cockpit-pathstoml). |
| `--antigravity-dir` | Overrides `cockpit-paths.toml` / default multi-root Antigravity discovery with one directory. Searched for `<hash>/antigravity-acp/brain/<uuid>`, `antigravity-acp/brain/<uuid>`, `<hash>/brain/<uuid>`, `brain/<uuid>`, `<uuid>/.system_generated/logs/transcript.jsonl`, and top-level headless ACP `*.jsonl`. |
| `--antigravity-billing` | `unknown`. Billing mode for Antigravity sessions (`subscription`, `api`, or `unknown`), since Antigravity transcripts carry no billing mode. |
| `--antigravity-plan` | Unset. Subscription plan label for Antigravity sessions (for example `google-ai-ultra`, `google-ai-pro`, or `team-standard`); requires `--antigravity-billing subscription`. |
| `--t3-db` | Enabled `t3` cockpit `profiler.sqlite_db` (falling back to `backup.sqlite_db`) from `cockpit-paths.toml` (disabled when `t3` is `enabled = false` or absent in the file), else optional `~/.t3/userdata/statev2.sqlite` (honoring `T3CODE_HOME`). |
| `--t3-project` | The T3 project whose workspace root is the project root. Without the flag, no such project means T3 is absent for this project (`coverage.t3.reason`). A given id that does not exist is an error. |
| `--claude-dir` | `~/.claude/projects` |
| `--codex-db` | `~/.codex/state_5.sqlite` |
| `--codex-archive` | `~/.codex/archived_sessions` |
| `--codex-sessions` | `~/.codex/sessions`. Searched, with the archive, for the earlier rollout segments of resumed threads. |
| `--billing-log` | `~/.local/state/claude-api/decisions.jsonl` (Claude only). |
| `--pricing` | The built-in `pricing.toml`. |
| `--archive-root DIR` | `[agentprof] archive_roots`, else the directory of `[lab.archive] start`. Repeat the flag for several roots. See [Archive lookups](schemas.md#archive-lookups). |
| `--timezone` | `[project] timezone`, else the system zone. Used for `by_day`. |
| `--include-titles` | Off. Adds thread and session titles to the records. |
| `--jobs` | Available cores, at most 8. The number of parallel Codex rollout readers. |
| `--format` | `text` or `jsonl` (default `text`). |

The detector threshold flags are listed under [Rules](rules.md#rules).

> **Note (Claude support):** Read-only historical Claude transcript support (`--claude-dir`, `--billing-log`, and related parsing) is retained, but it is untested against live Claude—the maintainer does not use Claude and does not intend to test anything using Claude. Users and contributors may use or adapt Claude support as they see fit.

### Discovery and `cockpit-paths.toml`

`agentprof` is cockpit-agnostic and requires zero T3 installation. By default, `scan` loads `~/.config/agents/cockpit-paths.toml` (`schema_version = 1`), merged with an optional host-local overlay `~/.local/state/agents/cockpit-paths.local.toml` (matched by cockpit `id`, so a host can toggle `enabled = false` on `t3` or `enabled = true` on `orca` without code edits):

```toml
schema_version = 1

[core]
transcript_globs = [
  "~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl",
  "~/.local/share/agent-board/state/transcripts/**/*.jsonl",
]
worktree_roots = [
  "~/.local/share/agent-board/worktrees",
]
exclude_paths = [
  "~/.local/state/agent-board/secrets",
]

[[cockpits]]
id = "orca"
enabled = true
entrypoint = "orca"
transcript_globs = [
  "~/Library/Application Support/orca/agy-sessions/*/brain/*/.system_generated/logs/transcript.jsonl",
]
worktree_roots = [
  "~/orca/workspaces",
]

[[cockpits]]
id = "t3"
enabled = true
entrypoint = "t3-code"
transcript_globs = [
  "~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/*/.system_generated/logs/transcript.jsonl",
]
worktree_roots = [
  "~/.t3/worktrees",
]

[cockpits.profiler]
sqlite_db = "~/.t3/userdata/statev2.sqlite"
```

Discovery rules and defaults:

- **Fallback when absent:** if the default `~/.config/agents/cockpit-paths.toml` does not exist (and neither `--cockpit-paths` nor `COCKPIT_PATHS_CONFIG` was set), `agentprof` falls back to scanning standalone `agy` CLI (`~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl`), headless `agent-board` ACP (`~/.local/share/agent-board/state/transcripts/**/*.jsonl`, honoring `BOARD_HOME`), Orca (`~/Library/Application Support/orca/agy-sessions/*/brain/*/.system_generated/logs/transcript.jsonl`), and T3 (`~/.t3/userdata/providers/antigravity/*/antigravity-acp/brain/*/.system_generated/logs/transcript.jsonl`, honoring `T3CODE_HOME`), with worktree root `~/.local/share/agent-board/worktrees` and optional T3 SQLite `~/.t3/userdata/statev2.sqlite`. Passing an explicit `--cockpit-paths` or `COCKPIT_PATHS_CONFIG` / `COCKPIT_PATHS_LOCAL` file that does not exist is an error.
- **Path expansion:** `~` expands to `$HOME`; `~/.t3/...` expands through `$T3CODE_HOME` when set; `~/.local/share/agent-board/...`, `$BOARD_HOME/...`, and `${BOARD_HOME}/...` expand through `$BOARD_HOME` when set. Globs support `*`, `?`, and recursive `**`.
- **Cockpit precedence and `client` attribution:** enabled `[[cockpits]]` globs are indexed before `[core]` globs so cockpit-specific transcripts receive that cockpit's `entrypoint` as `client` (for example `orca` or `t3-code`). When an `orca` cockpit is enabled, the macOS `~/Library/Application Support/orca/agy-sessions/*/brain/*/.system_generated/logs/transcript.jsonl` glob is included automatically even if omitted from its `transcript_globs`. Core globs attribute `client` as `antigravity-cli`, `agent-board`, `orca`, `antigravity-acp`, or `antigravity`.
- **Transcript precedence:** native brain transcripts (`<brain>/<uuid>/.system_generated/logs/transcript.jsonl`) take precedence over headless ACP JSON-RPC logs (`run-*.jsonl`) for the same session id; ACP logs are parsed as fallback when no native brain transcript exists, and T3 `orchestration_v2_projection_turn_items` is the final fallback when a brain transcript rotated off disk.
- **Worktrees:** when `--project` is a main git repository checkout, sessions whose working directory is a linked git worktree of that repository under any active `worktree_roots` entry (from `[core]` or enabled `[[cockpits]]`) match with `match_basis = "cwd"`.
- **Mandatory secret exclusions:** `~/.local/state/agent-board/secrets`, `$XDG_STATE_HOME/agent-board/secrets` (when set), and all `[core] exclude_paths` entries are always skipped during glob traversal.
- **`scan.json` reporting:** `inputs.cockpit_paths` records `path`, `source` (`"file"` or `"fallback"`), `overlay`, and `enabled_cockpits`; `inputs.antigravity_dir` records the active `mode` and expanded `globs` (or `override: true` when `--antigravity-dir` is used); `coverage.antigravity` reports `transcript_files_indexed`, `acp_files_indexed`, `unreadable_dirs`, `main_sessions`, `subagent_sessions`, `by_match_basis`, and `transcripts` status counts.

### Missing inputs and damaged transcripts

A missing input file is reported in `scan.json` under `inputs` and `coverage`. It is not an error. Neither is a damaged transcript:

- An unreadable Antigravity directory, transcript file, or ACP file is skipped and counted in `coverage.antigravity.unreadable_dirs` / `unreadable_files`; non-UTF-8 lines count in `coverage.antigravity.invalid_utf8_lines`, and unparseable JSON lines count in `bad_lines`.
- A Claude line that is not valid UTF-8 counts as a bad line (`coverage.claude.invalid_utf8_lines`). A transcript that cannot be read is skipped and counted in `coverage.claude.unreadable_files`. Only those in the project's own directory under `~/.claude/projects` are listed by path, in `coverage.claude.unreadable`; the rest are counted in `unreadable_in_other_project_dirs`, so other projects' names stay out of the output.
- A Codex rollout segment that fails to open or decompress part-way marks the transcript `damaged`. Its tokens, `by_*` breakdowns, active and wall time become unknown, and a `transcript-damaged` finding is written. The tokens counted before the break are only reported in aggregate, as `coverage.codex.tokens_counted_before_damage_excluded`.

## `agentprof report`

```sh
agentprof report ./profile --out ./profile/report.md --top 15
```

Arguments and flags:

| Argument / Flag | Default |
|---|---|
| `<DIR>` | Required. Directory written by `agentprof scan`. |
| `--out` | Stdout. Write the Markdown report to this path instead. |
| `--top` | `10`. Rows in the top-sessions tables. |

Renders a Markdown summary of a scan directory. It covers:

- Totals by source and time by source.
- Main sessions vs subagents.
- Breakdowns by model, effort, day and billing mode.
- Long-context pricing: per model, the priced requests, how many had prompts over the model's long-context threshold, the surcharge the tier added over standard rates, and the cost of all the model's requests.
- Top sessions by tokens and by wall time.
- Tools and Codex operations.
- Archive lookups: the roots and their origin, the totals of the `archive` fields with both shares, and the sessions with the most archive greps. Without a root it shows the search counts only and says that no root is set.
- Web statuses and failing hosts.
- Errors, rate limits, compactions and aborts.
- T3 runs and linkage.
- Findings by rule.
- Coverage and cross-checks.

Every cost is labelled an API-equivalent estimate. Time and turn sums skip sessions where the value is unknown and say how many, for example `6 (1 unknown)`.

`report` reads only schema major version 1 (`rf.session/1`, `rf.finding/1`, `agentprof.scan/1`, or a later minor such as `rf.session/1.1`); any other version is an error naming the file and line. When stdout is closed early (for example `| head`), it stops quietly with exit code 0.

## `research.toml`

```toml
[project]
timezone = "Asia/Tokyo"

[agentprof]
out = "profile"            # relative paths resolve against this file's directory
archive_roots = ["docs/research"]   # see Archive lookups
# antigravity_billing = "subscription"
# antigravity_plan = "google-ai-ultra"
# cockpit_paths, antigravity_dir, t3_db, t3_project, claude_dir, codex_db, codex_archive, codex_sessions, billing_log, pricing
```

Flags override the file. Unknown keys in `[agentprof]` are an error. Of the other tools' tables, agentprof reads one key: `[lab.archive] start`, the default for the archive root.

## Selection

A session is in scope when one of these holds. `match_basis` records the first that applies, in this order:

| `match_basis` | Rule |
|---|---|
| `cwd` | The recorded working directory is the project root or below it (or a linked git worktree of the project under an active `worktree_roots` entry). For Antigravity native brain transcripts, the working directory comes from sibling `conversation_summaries.db` `workspace_uris`, falling back to explicit cwd metadata in `transcript.jsonl` (record cwd fields, prompt `Command Working Directory:` / `Active Workspaces:` headers, or tool `Cwd` args). For headless ACP transcripts, it comes from `session/new` or `session/load` `params.cwd`. For Claude, a transcript must contain `"cwd":"<root>` followed by `"` or `/`. For Codex, `threads.cwd` must be within the root. |
| `t3-link` | A thread of the T3 project links to the session. |
| `parent` | Its parent session is in scope. This covers Antigravity `invoke_subagent` and `run_workflow` child conversations (discovered recursively via BFS, including retroactive linking if a child was eagerly seeded by `cwd`), Claude subagent files, and Codex spawned threads. |
| `t3-project` | T3 threads, which are selected by project id. |

## Pricing

`pricing.toml` (schema `agentprof.pricing/1`, embedded into the binary at build time and shipped as a reference copy in release archives) lists, per model across Anthropic, OpenAI, and Google Gemini:

- Standard-tier USD per million tokens for each token class (`input`, `cache_read`, `output`, and optional `cache_write_5m` / `cache_write_1h`).
- Optional long-context rates and their threshold.
- An optional context window (Claude and Google Gemini rows).
- The source URL and the date it was checked.

`[[server_tool]]` rows price server-side tools per 1,000 uses. Edit a copy and pass `--pricing` to change prices. Add a row only with an official source. See [Cost](schemas.md#cost) for per-request pricing mechanics and when a request stays unpriced.

## Billing mode

- **Antigravity:** native brain transcripts, headless ACP transcripts, and T3 turn items carry no per-session billing or plan metadata, so `billing.mode` defaults to `unknown`. To record how Antigravity sessions were billed (for example a Google AI Ultra/Pro or Team subscription versus pay-as-you-go API / BYOK), set `--antigravity-billing <subscription|api|unknown>` (and optional `--antigravity-plan <name>` when `subscription`) or `[agentprof] antigravity_billing` / `antigravity_plan` in `research.toml`. Regardless of billing mode, `cost.usd` remains an API-equivalent estimate priced at the official Google Gemini API standard paid-tier list prices in `pricing.toml` (matching Claude and Codex subscription sessions).
- **Claude:** the latest decision in the billing log made for the same directory at most 120 s before the session's first record. Otherwise the mode is `unknown`. A decision is a line whose `mode` is `api`, `subscription` or `passthrough`. The log's `refused` lines (written after a refused run) and `cost` lines describe a run that already started, so they never set a mode; `coverage.billing.other_lines` counts them, and `bad_lines` counts lines that do not parse or have another mode. A subagent inherits its session's mode, with a basis that says so; only a subagent whose session is not in the scan is looked up by its own first record.
- **Codex:** `subscription` when the rollout's rate-limit snapshots carry a `plan_type`. Otherwise the mode is `unknown`.
