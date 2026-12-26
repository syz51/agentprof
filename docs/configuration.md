# Configuration and CLI reference

## `agentprof scan`

```sh
# Profile every session whose working directory is the project or below it.
agentprof scan --project ~/code/thesis --out ./profile

# Pin the T3 project, print findings as JSON Lines, and tighten two rules.
agentprof scan --project ~/code/thesis --out ./profile \
  --t3-project 0b4c... --format jsonl --reread-min 3 --idle-gap-minutes 20

# Use inputs copied elsewhere.
agentprof scan --project /work/thesis --out ./profile \
  --claude-dir ./copy/claude-projects --codex-db ./copy/state_5.sqlite \
  --t3-db ./copy/statev2.sqlite --billing-log ./copy/decisions.jsonl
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
| `--t3-project` | The T3 project whose workspace root is the project root. Without the flag, no such project means T3 is absent for this project (`coverage.t3.reason`). A given id that does not exist is an error. |
| `--claude-dir` | `~/.claude/projects` |
| `--codex-db` | `~/.codex/state_5.sqlite` |
| `--codex-archive` | `~/.codex/archived_sessions` |
| `--codex-sessions` | `~/.codex/sessions`. Searched, with the archive, for the earlier rollout segments of resumed threads. |
| `--t3-db` | Enabled `t3` cockpit `profiler.sqlite_db` from `cockpit-paths.toml` (disabled when `t3` is `enabled = false`), else optional `~/.t3/userdata/statev2.sqlite` (honoring `T3CODE_HOME`). |
| `--antigravity-dir` | Overrides `cockpit-paths.toml` / default multi-root Antigravity discovery with one directory. Searched for `<hash>/antigravity-acp/brain/<uuid>`, `<hash>/brain/<uuid>`, `brain/<uuid>`, `<uuid>/.system_generated/logs/transcript.jsonl`, and top-level ACP `*.jsonl`. |
| `--cockpit-paths` | `~/.config/agents/cockpit-paths.toml` (or `COCKPIT_PATHS_CONFIG`), merged with optional host overlay `~/.local/state/agents/cockpit-paths.local.toml` (`COCKPIT_PATHS_LOCAL`). When absent, falls back to `~/.gemini/antigravity-cli/brain`, `$BOARD_HOME/state/transcripts`, Orca `~/Library/Application Support/orca/agy-sessions/*/brain`, and optional T3 paths. |
| `--billing-log` | `~/.local/state/claude-api/decisions.jsonl` |
| `--antigravity-billing` | `unknown`. Billing mode for Antigravity sessions (`subscription`, `api`, or `unknown`), since Antigravity transcripts carry no billing mode. |
| `--antigravity-plan` | Unset. Subscription plan label for Antigravity sessions (for example `google-ai-ultra`, `google-ai-pro`, or `team-standard`); requires `--antigravity-billing subscription`. |
| `--pricing` | The built-in `pricing.toml`. |
| `--archive-root DIR` | `[agentprof] archive_roots`, else the directory of `[lab.archive] start`. Repeat the flag for several roots. See [Archive lookups](schemas.md#archive-lookups). |
| `--timezone` | `[project] timezone`, else the system zone. Used for `by_day`. |
| `--include-titles` | Off. Adds thread and session titles to the records. |
| `--jobs` | Available cores, at most 8. The number of parallel Codex rollout readers. |
| `--format` | `text` or `jsonl` (default `text`). |

The detector threshold flags are listed under [Rules](rules.md#rules).

### Missing inputs and damaged transcripts

A missing input file is reported in `scan.json` under `inputs` and `coverage`. It is not an error. Neither is a damaged transcript:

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
t3_project = "0b4c..."
archive_roots = ["docs/research"]   # see Archive lookups
# claude_dir, codex_db, codex_archive, codex_sessions, t3_db, antigravity_dir, cockpit_paths, billing_log, antigravity_billing, antigravity_plan, pricing
```

Flags override the file. Unknown keys in `[agentprof]` are an error. Of the other tools' tables, agentprof reads one key: `[lab.archive] start`, the default for the archive root.

## Selection

A session is in scope when one of these holds. `match_basis` records the first that applies, in this order:

| `match_basis` | Rule |
|---|---|
| `cwd` | The recorded working directory is the project root or below it (or a git worktree of the project under an active `worktree_roots` entry). For Claude, a transcript must contain `"cwd":"<root>` followed by `"` or `/`. For Codex, `threads.cwd` must be within the root. For Antigravity and headless ACP transcripts, the working directory comes from `session/new` `params.cwd`, sibling `conversation_summaries.db` `workspace_uris`, or explicit transcript cwd metadata. |
| `t3-link` | A thread of the T3 project links to the session. |
| `parent` | Its parent session is in scope. This covers Claude subagent files, Codex spawned threads and Antigravity `invoke_subagent` and `run_workflow` child conversations. |
| `t3-project` | T3 threads, which are selected by project id. |

## Pricing

`pricing.toml` (schema `agentprof.pricing/1`, embedded into the binary at build time and shipped as a reference copy in release archives) lists, per model across Anthropic, OpenAI, and Google Gemini:

- Standard-tier USD per million tokens for each token class (`input`, `cache_read`, `output`, and optional `cache_write_5m` / `cache_write_1h`).
- Optional long-context rates and their threshold.
- An optional context window (Claude and Google Gemini rows).
- The source URL and the date it was checked.

`[[server_tool]]` rows price server-side tools per 1,000 uses. Edit a copy and pass `--pricing` to change prices. Add a row only with an official source. See [Cost](schemas.md#cost) for per-request pricing mechanics and when a request stays unpriced.

## Billing mode

- **Claude:** the latest decision in the billing log made for the same directory at most 120 s before the session's first record. Otherwise the mode is `unknown`. A decision is a line whose `mode` is `api`, `subscription` or `passthrough`. The log's `refused` lines (written after a refused run) and `cost` lines describe a run that already started, so they never set a mode; `coverage.billing.other_lines` counts them, and `bad_lines` counts lines that do not parse or have another mode. A subagent inherits its session's mode, with a basis that says so; only a subagent whose session is not in the scan is looked up by its own first record.
- **Codex:** `subscription` when the rollout's rate-limit snapshots carry a `plan_type`. Otherwise the mode is `unknown`.
- **Antigravity:** native brain transcripts, headless ACP transcripts, and T3 turn items carry no per-session billing or plan metadata, so `billing.mode` defaults to `unknown`. To record how Antigravity sessions were billed (for example a Google AI Ultra/Pro or Team subscription versus pay-as-you-go API / BYOK), set `--antigravity-billing <subscription|api|unknown>` (and optional `--antigravity-plan <name>` when `subscription`) or `[agentprof] antigravity_billing` / `antigravity_plan` in `research.toml`. Regardless of billing mode, `cost.usd` remains an API-equivalent estimate priced at the official Google Gemini API standard paid-tier list prices in `pricing.toml` (matching Claude and Codex subscription sessions).
