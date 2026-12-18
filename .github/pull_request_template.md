## What and why

<!-- The change, the reason for it, and the issue it closes (Closes #...). -->

## Checklist

- [ ] `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, and `cargo test --locked` pass.
- [ ] Version in `Cargo.toml` and `Cargo.lock` is raised if the tool's behavior changed.
- [ ] Unit tests or integration tests (`tests/scan.rs`) cover the changed behavior.
- [ ] Schema changes (`rf.session/1`, `rf.finding/1`, `agentprof.scan/1`) remain backward compatible within major version 1, and any added `pricing.toml` row includes an official source URL and checked date.
- [ ] No private transcripts, personal paths, or secrets in code, fixtures, tests, or this description.
