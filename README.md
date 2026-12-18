# Daz

**Build games with an autonomous AI agent — on your phone.**

Daz is a bring-your-own-key (BYOK) Android app: you plug in any
OpenAI-style or Anthropic-style provider, and an autonomous agent plans,
builds, plays, and polishes complete HTML games for you — with a live game
preview, a real file manager and editor, a built-in per-session Linux
runtime, a built-in browser, sub-agents, skills, and MCP, all running on
device. The Rust core does the heavy lifting; a thin Kotlin/Compose shell
handles Android APIs.

- Status, milestones and the honest progress ledger: [PROGRESS.md](PROGRESS.md)
- Architecture, budgets, acceptance tests: [SPEC.md](SPEC.md)
- Every technical decision, with alternatives and fallbacks: [DECISIONS.md](DECISIONS.md)

## Repository layout

```
crates/
  daz-core      event-sourced session log, SQLite storage, config, context engineering
  daz-agent     agent loop, OpenAI/Anthropic streaming providers, tool registry,
                 malformed-call repair, compaction engine
  daz-tools     host-side file toolkit (read/edit/tree/grep/glob/diff/checkpoints)
  daz-server    per-session loopback game server (MIME, range, ES modules, WASM,
                 live-reload WebSocket, hot-apply protocol)
  daz-ffi       JNI bridge (JSON boundary, event callbacks, device tool bridge)
app/            Jetpack Compose Android shell (pure-black launch, chat, files,
                editor, settings, foreground agent service, game bridge, export)
.github/        CI: test, build (4 ABIs), emulator E2E + screenshots, release
```

## Building

Prerequisites: JDK 21, Android SDK (platform 36, build-tools 36), Android NDK
r27d (`27.2.12479018`), Rust stable, `cargo-ndk`, Gradle 8.14+ (the wrapper
jar is intentionally not committed; run `gradle wrapper` once locally if you
want it).

```bash
# 1. Build the Rust core for all four ABIs
cargo ndk -t arm64-v8a -t armeabi-v7a -t x86_64 -t x86 \
      -o app/build/rustJniLibs build --release -p daz-ffi

# 2. Build the APK (universal: all ABIs in one APK)
gradle assembleRelease

# Output: app/build/outputs/apk/release/app-release.apk
```

Run everything locally:

```bash
cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

CI does all of this on every push (see `.github/workflows/`), boots an
emulator, installs the APK, runs instrumented tests, and publishes
screenshots + recordings to the `screenshots` branch and workflow artifacts.
Releases: push a tag `v*` and the release workflow attaches a signed universal
APK with SHA-256 checksums and a changelog.

## License

MIT — see [LICENSE](LICENSE).
