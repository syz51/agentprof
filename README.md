# agentprof

A read-only profiler for coding-agent sessions—Antigravity (standalone CLI, Orca, T3 Code, and headless `agent-board` ACP), plus Claude Code, Codex, and T3 Code orchestration. It measures wall/active time, tokens, and API-equivalent cost from local records, attributes subagent and `run_workflow` child trees, and flags wasteful or risky patterns with file-and-line or row citations.

> **Note (Claude support):** Read-only historical Claude transcript support is retained, but it is untested against live Claude—the maintainer does not use Claude and does not intend to test anything using Claude. Users and contributors may use or adapt Claude support as they see fit.

Design rules:

- **Traceable.** Every number comes from named source records, and every finding cites a file and line or a database row.
- **No double counting by construction.** Antigravity native brain transcripts count each `PLANNER_RESPONSE` and `CHECKPOINT` once; headless ACP logs are parsed only when no native brain transcript exists; `invoke_subagent` and `run_workflow` children are attributed separately with `parent_id` and `depth`. Claude usage is counted once per API request across all transcripts. Codex usage is the sum of increments of its cumulative counter, with inherited history excluded. T3 threads carry no tokens; their tokens are counted in the native sessions they link to.
- **Unknown stays unknown.** A model without a verified price gets cost `null` and is listed as unpriced. The tool never guesses a price or substitutes a default.
- **Read-only.** SQLite databases are opened with `mode=ro`, or with `immutable=1` when read-only mode fails and no `-wal` file exists. The tool writes only to `--out`, and it never writes `research.toml`.

```sh
agentprof scan --project ~/code/thesis --out ./profile
agentprof report ./profile --out ./profile/report.md --top 15
```

## Install

Download a prebuilt binary (Linux `x86_64`/`aarch64`, macOS Apple Silicon/Intel) and verify `SHA256SUMS` from [GitHub Releases](https://github.com/syz51/agentprof/releases), or install from source with Rust 1.89 or later (edition 2024; SQLite is bundled):

```sh
cargo install --git https://github.com/syz51/agentprof --locked
```

From a local clone:

```sh
cargo install --path . --locked
```

> **Warning:** `agentprof` on `crates.io` is an unrelated crate — do not run `cargo install agentprof`.

## Quickstart

Profile every session whose working directory is the project root, below it, or in a linked git worktree under a configured `worktree_roots` directory, then render a Markdown report:

```sh
agentprof scan --project ~/code/thesis --out ./profile
agentprof report ./profile --out ./profile/report.md --top 15
```

By default, `scan` reads `~/.config/agents/cockpit-paths.toml` (with optional host overlay `~/.local/state/agents/cockpit-paths.local.toml`)—or falls back cleanly when absent with zero T3 installation required—to discover Antigravity transcripts across standalone `agy` CLI (`~/.gemini/antigravity-cli/brain`), headless `agent-board` ACP (`$BOARD_HOME/state/transcripts`), Orca (`~/Library/Application Support/orca/agy-sessions/*/brain`), and optional T3 Code (`~/.t3/userdata/...`), alongside Claude Code and Codex. It recursively attributes Antigravity `invoke_subagent` and `run_workflow` child conversations to their parent sessions.

`scan` writes `sessions.jsonl` (`rf.session/1`), `findings.jsonl` (`rf.finding/1`), and `scan.json` (`agentprof.scan/1`) atomically into `--out`, and prints a text summary (or findings JSONL with `--format jsonl`) to stdout. Add `--cockpit-paths`, `--antigravity-dir`, `--antigravity-billing`, `--t3-project <ID>`, `--archive-root <DIR>`, or rule threshold flags as needed — or store defaults in `research.toml`.

## Running in CI

```yaml
- name: Profile agent sessions
  run: |
    version="0.9.1"
    archive="agentprof-${version}-x86_64-unknown-linux-gnu.tar.gz"
    mkdir -p "$RUNNER_TEMP/agentprof"
    curl -fsSL -o "$RUNNER_TEMP/agentprof/${archive}" "https://github.com/syz51/agentprof/releases/download/v${version}/${archive}"
    curl -fsSL -o "$RUNNER_TEMP/agentprof/SHA256SUMS" "https://github.com/syz51/agentprof/releases/download/v${version}/SHA256SUMS"
    (cd "$RUNNER_TEMP/agentprof" && sha256sum --check --ignore-missing SHA256SUMS && tar -xzf "${archive}")
    "$RUNNER_TEMP/agentprof/agentprof-${version}-x86_64-unknown-linux-gnu/agentprof" scan \
      --project . --out "$RUNNER_TEMP/profile" --format jsonl
```

## Commands and exit codes

Full flags, `cockpit-paths.toml` discovery, `research.toml` keys, selection rules, and report sections live in [docs/configuration.md](docs/configuration.md).

| Command | Summary |
|---|---|
| `agentprof scan [OPTIONS]` | Select project sessions across Antigravity (standalone CLI, Orca, T3, headless ACP), Claude Code, Codex, and T3 orchestration; emit `sessions.jsonl`, `findings.jsonl`, and `scan.json`. |
| `agentprof report <DIR> [--out FILE] [--top N]` | Render a Markdown summary of a scan directory (totals, breakdowns, long-context surcharge, archive lookups, findings, coverage, cross-checks). |

| Exit code | Meaning |
|---|---|
| `0` | No `error` finding. |
| `1` | At least one `error` finding. |
| `2` | Usage error, a `--t3-project` id that does not exist, or an I/O or parse failure that stops the scan. |

## Privacy and limitations

### Privacy

By default, outputs contain no message text, tool input or tool output.

- Titles appear only with `--include-titles`.
- Commands are reduced to a hash and the program name.
- File paths appear in `file-reread` findings and as evidence. Every path the tool writes shows the home directory as `~`, and so does any other `/Users/<name>` or `/home/<name>` prefix.
- A program name is the first word of the command after `NAME=value` assignments and `env` with its options, with shell quoting removed. Anything that is not a plain program name, such as a word containing `=`, becomes `unknown`, so an inline secret never reaches a finding.
- Secret paths (`~/.local/state/agent-board/secrets`, `$XDG_STATE_HOME/agent-board/secrets`, and every `exclude_paths` entry in `cockpit-paths.toml`) are always skipped during glob traversal.

### Limitations

- Antigravity brain transcripts and headless ACP logs carry no billing or plan metadata, so `billing.mode` stays `unknown` unless configured via `--antigravity-billing` / `[agentprof] antigravity_billing`.
- Headless ACP `session/prompt` `result.usage` aggregates tokens per turn rather than per model request (used only when no native brain `transcript.jsonl` exists on disk); `max_prompt_tokens` then comes from `usage_update` events, and non-zero `cachedWriteTokens` map to `cache_write_unknown`.
- Codex cache writes are mapped to `cache_write_unknown`. Codex logs have not been seen to report non-zero cache writes.
- Codex segments are matched by file name (`rollout-<time>-<thread>[_<segment>].jsonl[.zst]`) in `--codex-sessions` and `--codex-archive`. Segments elsewhere are not found; their usage then shows as `untracked_tokens`.
- A later Codex segment can resume from an earlier state: it restarts the last turn, and its first counter continues from the value before that turn, below the previous segment's last counter. The rolled-back requests were made, so their tokens stay in `total`; the segment's first request counts as its own `last_token_usage`, and no `counter-decrease` is reported. The thread's last counter, and `threads.tokens_used`, then omit the rolled-back tokens. `coverage.codex.segment_rewinds` gives the `count`, the `rewound_tokens`, and `starting_counter_unmatched`, rewinds whose starting value is no earlier counter of the thread; each such thread has a note.
- Codex `openPage` web actions carry no HTTP status and are counted as `no-status`.
- Claude billing mode is only as complete as the billing log. With no matching decision, it is `unknown`.
- T3 run times measure orchestration. A run's native session may continue after T3 marks the run complete.
- Malformed Claude content blocks are skipped individually (preserving sibling blocks in the same message) and counted in the session's `notes` (`<N> unparseable content block(s) skipped`); malformed T3 run payloads default to `unknown` and are counted in the session's `notes` (`<N> malformed T3 run payload(s) defaulted to unknown`).

## Documentation

- [docs/configuration.md](docs/configuration.md) — `scan` and `report` CLI flags, `cockpit-paths.toml` discovery (Orca, T3, standalone CLI, headless ACP), `research.toml`, selection, `pricing.toml`, and billing mode.
- [docs/rules.md](docs/rules.md) — all profiling rules, thresholds, and `scan.json` cross-checks.
- [docs/schemas.md](docs/schemas.md) — `rf.session/1`, `rf.finding/1`, Antigravity/ACP/`run_workflow` attribution, archive lookups, time, cost mechanics, and T3 linkage.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Every pull request that changes the tool's behaviour raises the version in `Cargo.toml` and `Cargo.lock`. See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) for contribution and vulnerability-reporting guidelines.

## Licence

Licensed under either the [MIT licence](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your option.
