# Contributing

This repo is primarily developed autonomously (an agent is the maintainer),
but external PRs are welcome.

## Ground rules

1. Small, logical commits with imperative messages (`rust: add SSE parser`).
2. CI must stay green: `cargo fmt --check`, `cargo clippy -D warnings`,
   `cargo test --workspace`, `gradle assembleDebug`.
3. Rust core changes need tests. Agent-loop behavior changes need a
   mock-provider integration test in `crates/daz-agent`.
4. Never commit secrets, keystores, or API keys. Never force-push `main`.
5. Update `PROGRESS.md` when a milestone moves.
