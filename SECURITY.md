# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through GitHub:
[open a security advisory](https://github.com/syz51/agentprof/security/advisories/new).
Please do not open a public issue, pull request or discussion for them.

Include what an attacker can do, the affected command or input, the version or commit
(`agentprof --version`), and minimal steps to reproduce. Leave out private transcripts or
secrets; synthetic examples are enough.

This is a one-maintainer project. Expect an acknowledgement within a week, and a fix or a
plan once the report is confirmed. You will be credited in the advisory unless you ask not
to be.

## Supported versions

Only the latest release, and `main`, get fixes while the project is pre-1.0.

## Scope

`agentprof` reads local `research.toml` and `pricing.toml` files, Claude Code JSONL
transcripts, Codex SQLite databases and `.jsonl`/`.jsonl.zst` rollouts, Antigravity
transcripts, T3 Code SQLite databases, and billing logs in read-only mode, writes JSONL,
JSON, and Markdown outputs to `--out`, and makes no network requests. Issues involving
privacy-redaction bypasses (leaking message text, tool input/output, raw shell commands,
inline secrets, or unredacted home-directory paths into findings or sessions when
`--include-titles` is off), path traversal when reading inputs or writing `--out`, SQLite
read-only/immutable mode bypasses, or unbounded memory/CPU blowups on crafted transcripts or
zstd rollouts are in scope.
