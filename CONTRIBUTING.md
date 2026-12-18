# Contributing to agentprof

Thanks for helping. The project is pre-1.0, so open an issue before starting anything larger
than a focused fix so we can agree on the approach first.

## Set up

You need Rust 1.89 or later (`rustup` installs the stable toolchain). SQLite is bundled.

```sh
git clone https://github.com/syz51/agentprof
cd agentprof
cargo test --locked
```

Inspect the CLI without writing into the repository checkout:

```sh
cargo run -- --help
cargo run -- scan --help
```

Or run a scratch scan against an empty temporary directory:

```sh
bin="$PWD/target/debug/agentprof"
cargo build --bin agentprof
tmp="$(mktemp -d)"
"$bin" scan --project "$tmp" --out "$tmp/profile" \
  --claude-dir "$tmp/none" --codex-db "$tmp/none.sqlite" \
  --t3-db "$tmp/none.sqlite" --antigravity-dir "$tmp/none" \
  --billing-log "$tmp/none.jsonl"
"$bin" report "$tmp/profile"
rm -rf "$tmp"
```

## Before you push

Run the checks in [README.md](README.md#development):

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

CI runs these checks on stable Rust and runs `cargo test --locked` on the MSRV (`1.89.0`) on
every pull request.

## Conventions

- Every pull request that changes the tool's behavior raises the version in `Cargo.toml` and
  `Cargo.lock`.
- Keep the four design rules intact: traceable source citations, no double counting by
  construction, unknown stays unknown (never add a `pricing.toml` row without an official
  source URL and checked date), and read-only input access.
- Keep default outputs free of message text, tool input/output, raw commands, inline secrets,
  and unredacted home-directory paths.
- Add unit tests in `src/` or integration tests in `tests/scan.rs` for every behavior change
  or bug fix.
- Keep `rf.session/1`, `rf.finding/1`, and `agentprof.scan/1` backward compatible within
  major version 1 (see [docs/schemas.md](docs/schemas.md)).
