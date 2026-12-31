# agentprof

- **Archetype:** `cli-library-plugin` (Rust CLI: `agentprof`, edition `2024`, MSRV `1.89`)
- **Board:** `research-factory` (track all work on the board, not ad-hoc TODO lists)
- **Day-0 `$0` Oracle:** Format, lint (`-D warnings`), locked unit/integration tests, and Tier-1 public-repository structural hygiene
- **Harness:** `AGENTS.md` + SHA-pinned PR CI (`.github/workflows/ci.yml`, `.github/workflows/release.yml`)

## Verification (`$0` Offline Floor)

Run these deterministic offline checks before committing or requesting review:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked --quiet
uv run --no-project python -B scripts/check_public_hygiene.py
```

CI runs these checks on stable Rust and runs `cargo test --locked` on MSRV `1.89.0` on every pull request.

## Conventions

- Keep the four design rules intact: traceable source citations, no double counting by construction, unknown stays unknown (never add a `pricing.toml` row without an official source URL and checked date), and read-only input access (see [CONTRIBUTING.md](CONTRIBUTING.md)).
- Keep default outputs free of message text, tool input/output, raw commands, inline secrets, and unredacted home-directory paths.
- Preserve backward compatibility within major version 1 of shared schemas (`rf.session/1`, `rf.finding/1`, `agentprof.scan/1`) documented in [docs/schemas.md](docs/schemas.md).
- Add unit tests in `src/` or integration tests in `tests/scan.rs` for every behavior change or bug fix, and raise the version in `Cargo.toml` and `Cargo.lock` when a PR changes the tool's behavior.
- Keep GitHub Actions workflows pinned to full 40-character commit SHAs with minimal `permissions`.

## Public-Repository Hygiene

- Keep `scripts/check_public_hygiene.py` free of personal hostnames, domains, usernames, or private repo names (Tier-1 generic structural regexes only).
- Avoid absolute local home directory paths, Tailscale hostnames, CGNAT IPs, PEM private keys, and secret token prefixes in source, tests, and docs; use neutral fixture paths such as `/tmp/...` or `/work/...` (or `concat!` when testing home-prefix redaction).
- Host-local Tier-2 deny-patterns stay off Git in `~/.local/state/agents/public-hygiene-deny.json`.
