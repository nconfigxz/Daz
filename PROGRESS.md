# Daz — PROGRESS

**This file is the only memory that survives a context reset.** Update it
after every milestone. Status: what is DONE (with evidence), what is IN
FLIGHT, what is NEXT — plus the operational notes needed to resume.

Last updated: 2026-12-19 (session 1)

## Product snapshot

- Repo: `nconfigxz/Daz` (public, default branch `main`)
- Stack: Rust core (5 crates) + Kotlin/Compose shell; universal APK, 4 ABIs
- Current milestone: **M4/M5 boundary** (core + ffi done & tested; Android
  shell being built)

## Milestone status

| Milestone | Status | Evidence |
| --- | --- | --- |
| M0 repo + CI skeleton | IN FLIGHT (push pending) | this push |
| M1 daz-core | **DONE** | 23/23 tests (`cargo test -p daz-core`) |
| M2 daz-agent | **DONE** | 45/45 tests incl. 11 mock-provider loop E2E |
| M3 daz-server | **DONE** | 11/11 tests incl. WS hot-apply e2e |
| M4 daz-ffi runtime + JNI | **DONE (host-verified)** | 6/6 runtime tests; NDK build via CI pending |
| M5 Android shell | IN FLIGHT | files authored this session; CI compile loop pending |
| M6 preview + hot-apply + orientation | PARTIAL (server + shell JS done; shell wiring pending) | — |
| M7 browser + DOM engine | NOT STARTED | device tool schemas registered |
| M8 built-in Linux (proot/embedded) | NOT STARTED | device tool schemas registered; decision D-005 recorded |
| M9 skills + MCP | NOT STARTED | — |
| M10 sub-agents UI | NOT STARTED | core supports parallel registries; UI pending |
| M11 compaction polish | PARTIAL (engine + trigger done) | compaction tests green |
| M12 budgets/benchmarks | NOT STARTED | budget table in SPEC.md |
| M13 release v0.1.0 | NOT STARTED | release workflow ready; tag after M5/M6 green |

## What exists right now (files/commands)

Rust workspace `crates/`:
- `daz-core` — events (15 kinds, serde-tagged), SQLite WAL db (sessions/
  events/kv/notes), ModelInfo + UsageTracker + ring math, AppSettings +
  ProviderConfig (no keys stored), context builder (elide/dedupe/strip-base64/
  truncate with hints), memory notes, embedded game shell assets
  (`index.html`, `daz_shell.js`, `daz_shell.css`).
- `daz-tools` — SessionRoot (traversal-proof), read (line windows + char
  windows for minified files, shaped truncation), atomic write, edit_lines,
  replace, tree (prunes node_modules/.git/.daz), regex grep with caps+hints,
  glob, unified diff, snapshot/restore, project map, single `dispatch()`
  binding point for FFI.
- `daz-agent` — SSE parser, OpenAI + Anthropic providers (SSE streaming,
  tool-call accumulation, reasoning fields, usage, models fetcher), scripted
  MockProvider (text/tool/malformed/429/truncated/delayed turns), repair
  (fences/extraction/trailing commas), ToolRegistry (interior-mutable,
  meta-tools, group gating, stable schema order), agent loop (ordered event
  emission, parallel tool exec via JoinSet, host 60s/device 120s timeouts,
  spill-to-file outputs, stop/steer/continuation/stuck-detection/retry+backoff
  pre- and mid-stream, ring-threshold compaction), compaction engine
  (structured summary + validation + prose fallback), global system prompt.
- `daz-server` — per-session loopback server (MIME, single-range, ETag,
  no-cache, index + directory fallbacks, traversal refusal, HTML injection of
  live client, WS `/__daz/live` broadcast, `/__daz/client.js`).
- `daz-ffi` — Runtime (sessions+shell seeding, runs, servers, settings,
  fetch_models/test_connection, device-tool routing through JVM bridge with
  process-global pending map), 15 file tools registered with minimal schemas,
  13 device tools registered (screenshot/play/get_dom/console/perf/orientation/
  reload/ask_user/notify/linux/browser), JNI layer
  (`Java_dev_daz_app_CoreNative_*`: init/setBridge/createSession/callSync/
  callAsync/deviceToolResult/shutdown) using call_method_unchecked +
  GlobalRef + attach-per-call.

Local verification (this machine):
```bash
cd /home/z/my-project/daz
$HOME/.cargo/bin/cargo fmt --all
$HOME/.cargo/bin/cargo clippy --workspace --all-targets -- -D warnings   # PASS
$HOME/.cargo/bin/cargo test --workspace                                  # 102/102 PASS
```

## Operational notes / gotchas (learned the hard way)

- `rustup` needs manual install here: `curl -fsSL -o rustup-init https://sh.rustup.rs && chmod +x rustup-init && ./rustup-init -y --profile minimal` (piping into sh is blocked).
- jni 0.21: use `call_method_unchecked(obj, JMethodID, jni::signature::ReturnType::Primitive(Primitive::Void), &[JValue::Object(&s).as_jni()])` — `call_method` wants a *name string*, not a JMethodID.
- ToolRegistry needed interior mutability (RwLock on tools/host/enabled_groups) so meta-tools can register through `&Arc<Self>`.
- MockProvider: `AnyProvider::complete` routes Mock through the separate
  `completions` script (compaction tests depend on this); `with_delay` paces
  chunks for cancellation tests.
- Compaction guard: require ≥4 events *since the last compaction* or a
  threshold-0 model loops compactions forever.
- Workspace `repository` field removed (unused warning under -D warnings).
- Android Gradle: wrapper jar NOT committed; CI uses setup-gradle with
  gradle-version 8.14.2 and calls `gradle` directly.

## Next actions (in order)

1. Push M0–M4 to `main` in logical commits; watch `ci.yml` (rust) green.
2. Author Android shell (`app/`): Gradle project, manifest, pure-black theme,
   CoreNative + CoreBridge, screens (Setup/Main/Chat/Files/Editor/Settings),
   AgentService, GameWebView + JS bridge, SecretStore (Keystore), exporter.
3. Push `build.yml`-triggering commit; fix Gradle/NDK issues from CI logs
   (expect: sdkmanager NDK id, compose plugin version, jniLibs wiring).
4. `emulator.yml`: connected tests + screenshots → verify black launch, chat
   streaming, file manager on emulator evidence.
5. M7–M12 in SPEC order; keep every milestone green before starting the next.
6. Tag `v0.1.0` once M5/M6 evidence exists; release workflow attaches APK.

## Decisions log

See [DECISIONS.md](DECISIONS.md) (D-001 … D-016). Naming: product **Daz**;
rename-capable via GitHub redirect.
