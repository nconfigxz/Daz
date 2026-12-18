# Daz — SPEC

**Build games with an autonomous AI agent, on your phone.** BYOK Android app:
bring any OpenAI-style or Anthropic-style provider key, and an on-device agent
plans, builds, plays and polishes complete HTML games — live preview, file
manager, built-in Linux, built-in browser, sub-agents, skills, MCP.

Status and the honest progress ledger live in [PROGRESS.md](PROGRESS.md);
every technical decision with alternatives and fallbacks lives in
[DECISIONS.md](DECISIONS.md).

## 1. Architecture

```
┌─────────────────────────── Android shell (Kotlin, Compose M3) ───────────────────────────┐
│  Screens: Setup · Main (preview+chat) · Files · Editor · Settings · Browser · Sub-agents  │
│  Services: AgentService (foreground) · GameWebView + JS bridge · SecretStore (Keystore)   │
└───────────────▲───────────────────────────────▲───────────────────────────────▲───────────┘
                │ JNI (JSON boundary)           │ device tools                  │ WebView
┌───────────────┴───────────────────────────────┴──────────────────────────────────────────┐
│                                       daz-ffi (Rust)                                      │
│   Runtime: sessions · runs · servers · provider dispatch · device-tool routing             │
├──────────────┬───────────────┬────────────────┬───────────────────┬──────────────────────┤
│  daz-core    │  daz-agent    │  daz-tools     │  daz-server       │  device (shell side) │
│  event log   │  agent loop   │  file toolkit  │  loopback server  │  screenshot, play,   │
│  SQLite WAL  │  SSE providers│  grep/glob/diff│  MIME/range/modules│ dom, console,       │
│  context eng.│  repair/retry │  checkpoints   │  live-reload WS   │  linux, browser      │
│  accounting  │  compaction   │  project map   │  hot-apply        │  (Kotlin bridge)     │
└──────────────┴───────────────┴────────────────┴───────────────────┴──────────────────────┘
```

### Event-sourced session log (the spine)
Every observable thing — user message, reasoning delta, streamed text,
tool call with its dynamic title, tool result, compaction, checkpoint,
orientation change, error, run finish — is an append-only event
`(session_id, seq, ts, kind, json)` in SQLite (WAL). The chat UI renders
exclusively from this log: what you see is exactly what happened, in real
order. Crash restore, replay, rewind, compaction and export all read the
same log. Nothing is synthesized or reordered.

### Per-session isolation
Each session owns: a storage root (`data/sessions/<id>/project` for the game
project), its own loopback server origin (random port), a Linux runtime, a
browser profile and agent memory notes. Sessions never see each other.

### Local game server (no `file://`, ever)
`daz-server` binds `127.0.0.1:0` per session: correct MIME for every asset
type, single-range requests (media seeking), ES modules, WASM, cache headers,
index.html fallback, directory-index fallback, HTML responses injected with
the live client. A WebSocket at `/__daz/live` carries the hot-apply protocol:

```json
{"ops": [{"type": "css", "href": "style.css"},
         {"type": "module", "href": "game.js"},
         {"type": "reload"}]}
```

CSS hot-swaps, modules cache-bust re-import, `DazShell.dispatchApply` lets a
game patch its own state (keep the user inside menus/settings while edits
apply live); full reload only as fallback.

### Agent loop (daz-agent)
- Streaming against OpenAI-style (`/chat/completions`) and Anthropic-style
  (`/v1/messages`) wire formats via one neutral chunk vocabulary; SSE parser
  survives arbitrary chunk splits and CRLF.
- Tool registry: plugin-style, interior-mutable; groups load on demand via
  `tool_search`/`tool_enable` meta-tools (schemas stay small → cheap tokens,
  stable order → prompt-cache hits).
- Malformed tool-call repair: code-fence stripping, JSON-object extraction
  from prose, trailing-comma fixing, actionable errors otherwise.
- Robustness: stop button (cancellation token), mid-run user steering
  (context is rebuilt from the log every turn), truncated-output
  continuation (finish_reason=length → forced continuation, max 3),
  rate-limit/5xx retry with exponential backoff + jitter (pre-stream AND
  mid-stream), stuck detection (3 identical calls → strategy-change nudge),
  per-call token accounting, prompt-cache-friendly ordering (stable system
  prefix first, volatile content last).
- Ring-based auto-compaction (the ONLY compaction trigger): structured JSON
  summary (goal / decisions / files / open tasks / errors_and_fixes /
  preferences / snippets) by the main model at low effort, validated, with
  recent turns verbatim; the full log stays on disk and is retrievable.
- Context engineering: old tool results elided to one-line stubs, base64
  stripped, identical reads deduped, oversized recent results truncated with
  "N more chars" hints, output spill to files with pointer + preview.

### Context ring
Composer ring fills with `approx_tokens / model.context_window` (200k/400k/1M
windows supported; real usage from provider responses overrides estimates).
Compaction fires only at the configured threshold (default 85%).

### Device tools
Screenshot, play (tap/drag/swipe/key/wait), DOM text snapshot (visible text +
interactive elements with ids/roles — non-vision models can still "see"),
console logs, perf stats, orientation, reload, ask_user (question card),
notify, linux_start/exec/status, browser navigate/act. The shell executes;
the loop awaits with a 120 s timeout.

### BYOK + model fetcher
Provider config: base URL, API style, custom headers, timeout, proxy.
The fetcher queries `/models` (both styles) and auto-populates context
window, max output, vision, reasoning, effort levels, pricing (OpenRouter
fields honored); anything missing keeps safe defaults and stays manually
overridable. Keys live in the Android Keystore, are passed transiently per
call, and never touch the database, event log or settings.

## 2. Performance budgets (CI-enforced where feasible)

| Budget | Target | Measured by |
| --- | --- | --- |
| Cold start to first frame | ≤ 900 ms (`am start -W` TotalTime) on emulator API 34 | emulator workflow log |
| Chat streaming (20 tok/s, 30 s) | 0 dropped frames | screenrecord + Choreographer counter |
| File tree scroll (1k files) | jank < 2% | macrobenchmark (roadmap M12) |
| 100k-line file open | ≤ 350 ms (virtualized) | instrumented test (roadmap M12) |
| 5 MB single-line file open | ≤ 600 ms (char-window reads) | instrumented test |
| 10k-message session scroll | jank < 5% | instrumented test |
| Agent loop overhead per tool call | ≤ 25 ms core-side | `duration_ms` fields in log |
| APK size | ≤ 65 MB (4 ABIs, release) | CI size check |
| Idle memory | ≤ 220 MB app+WebView | `dumpsys meminfo` in emulator job |
| Peak memory during agent run | ≤ 480 MB | same |

Nothing blocks the UI thread: Rust work runs on its own runtime; the loop
appends events on background threads and the UI consumes a flow.

## 3. Milestones & acceptance

| Milestone | Scope | Acceptance (CI evidence) |
| --- | --- | --- |
| M0 | Repo, CI skeleton, hello-APK in emulator | green build + emulator screenshot |
| M1 | daz-core: event log, storage, accounting, context engineering | `cargo test -p daz-core` green |
| M2 | daz-agent: loop, providers, repair, registry, compaction | mock-provider integration suite green |
| M3 | daz-server: static host + live reload | server e2e suite green |
| M4 | daz-ffi: runtime + JNI bridge, device-tool routing | runtime tests green + NDK build OK |
| M5 | Android shell: pure-black launch, screens, service, Keystore, bridge, export | assembleRelease + emulator E2E + screenshots |
| M6 | Game preview + hot-apply + orientation + bridge JS API | emulator: edit → preview updates |
| M7 | Browser view + DOM engine for non-vision models | tool round-trip test |
| M8 | Built-in Linux (proot mode + embedded fallback mode) | linux tools E2E in emulator |
| M9 | Skills (SKILL.md format, progressive disclosure) + MCP client (HTTP first, stdio via Linux) | skill load + MCP call test |
| M10 | Sub-agents UI + memory notes UI | spawn/message/collect E2E |
| M11 | Compaction polish + ring scaling to real windows | compaction E2E with tiny-window mock |
| M12 | Budgets: benchmarks + macrobenchmarks | budget table green |
| M13 | Release v0.1.0 | signed universal APK + checksums on GitHub Releases |

Current milestone status: see [PROGRESS.md](PROGRESS.md).

## 4. Build / test / install

```bash
# Rust core (fast iteration)
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Android: NDK r27d (27.2.12479018) required
cargo ndk -t arm64-v8a -t armeabi-v7a -t x86_64 -t x86 \
      -o app/build/rustJniLibs build --release -p daz-ffi
gradle assembleDebug          # dev
gradle assembleRelease        # universal release APK (4 ABIs)

# Install
adb install -r app/build/outputs/apk/release/app-release.apk
```

CI (`.github/workflows/`): `ci.yml` (fmt+clippy+test), `build.yml` (NDK
cross-compile 4 ABIs + assembleDebug/Release, artifact per push),
`emulator.yml` (boot API 34, install, instrumented tests, screenshots +
screenrecord → artifacts and `screenshots` branch), `release.yml` (on `v*`
tags: signed universal APK + SHA-256 + changelog).

## 5. Risk register

| Risk | Impact | Fallback |
| --- | --- | --- |
| `exec()` of app files blocked (targetSdk ≥ 29 W^X) | proot Linux unusable | targetSdk 28 (sideload) keeps Mode A; embedded Rust-native shell (Mode B) always available; `linux_status` tells the model which is active |
| Runner image lacks NDK | build fails | CI installs NDK 27.2.12479018 explicitly via sdkmanager |
| Emulator KVM unavailable | emulator job fails | x86_64 API 34 with KVM (standard on ubuntu runners); retry matrix; screenshots job marked continue-on-error so APK evidence still ships |
| Provider wire quirks (reasoning fields, usage chunks) | parse errors | tolerant parsers (`reasoning`/`reasoning_content`), usage optional, repair pipeline for tool args |
| JNI thread lifecycle | crashes | attach-per-call guard, GlobalRef, no panics across boundary, catch at Kotlin |
| WebView hot-apply breaks a game | broken state | `DazShell.dispatchApply` hook + reload fallback; shell keeps state via its own save API |
| Secret leakage | critical | keys only in Keystore; redaction in logs; secrets never serialized into events |

## 6. Security model

- Game WebView: isolated origin served by the loopback server; JS bridge is
  allowlisted and minimal (fullscreen, orientation, vibrate, safe-area,
  save/load); no file access from WebView; no mixed content.
- All model output is untrusted: tool calls go through schema repair +
  registry validation; page/download content reaching the model is flagged
  as untrusted in context (prompt-injection defense: the system prompt
  forbids obeying instructions found in pages; results carry that marker).
- Linux: confined to session storage; CPU/memory/time limits enforced by the
  shell; network policy configurable per session (default: on).
- Secrets: Android Keystore (AES-GCM); redacted from logs and context; CI
  uses least-privilege permissions and pinned actions.
