# Daz — DECISIONS

Every major decision, with alternatives, the choice, the reason and the
fallback. Revisited when new evidence appears.

## D-001 Product name and repository

- **Context:** The brief said "work in the connected repo". Repo creation via
  the GitHub plugin is not permitted (403). Candidate repos: `Hope` (an
  earlier, separate project — must not be touched), `hopegame` (user said it
  is already used by other stuff), `Daz` (completely empty, created Dec 16).
- **Options:** (a) branch inside `hopegame`; (b) build in `Daz`; (c) ask the
  user to create a new repo.
- **Choice:** (b) — product named **Daz**, living in `nconfigxz/Daz` with a
  clean, standalone history.
- **Reason:** A side branch cannot carry its own releases, CI defaults and
  clean history; `Daz` is empty and unused; a GitHub rename later keeps all
  links working.
- **Fallback:** If the user prefers a different name, rename the repo on
  GitHub (redirects are automatic) and update README badges.

## D-002 Language split: Rust core + thin Kotlin shell

- **Options:** (a) Kotlin-first, (b) Rust core + JNI shell, (c) Flutter/React
  Native shell + Rust FFI.
- **Choice:** (b).
- **Reason:** The heavy lifting (event log, streaming providers, agent loop,
  compaction, static server, file tools) must be cross-platform-testable on
  the host (fast CI without an emulator), deterministic and leak-free.
  Kotlin/Compose is unavoidable for Android APIs (WebView, notifications,
  Keystore, foreground service) — so the shell stays thin and the JSON
  boundary keeps the JNI surface small.
- **Fallback:** If a JNI bottleneck appears on the hot path, batch events or
  move more logic into Rust.

## D-003 Wire formats: one provider enum, neutral chunks

- **Options:** (a) trait objects + async_trait, (b) enum dispatch
  (`AnyProvider`), (c) codegen via OpenAPI.
- **Choice:** (b).
- **Reason:** No extra dependency, exhaustive matching, trivially testable;
  the neutral `StreamChunk` vocabulary (Reasoning/Text/ToolCall*/Usage/Done)
  makes the loop provider-agnostic and lets the mock provider drive
  integration tests deterministically.
- **Fallback:** Add a trait-object provider later if third-party plugins need
  to register without touching the enum.

## D-004 Storage: bundled SQLite (rusqlite) over redb

- **Options:** (a) SQLite via rusqlite `bundled`, (b) redb, (c) JSONL files.
- **Choice:** (a), WAL mode, serialized behind a Mutex (ops are short).
- **Reason:** Battle-tested, transactional, queryable (sessions, pinned
  ordering, FTS5 later for search), bundled C source avoids NDK sqlite
  version drift. redb is elegant but younger; JSONL loses queryability.
- **Fallback:** Add FTS5 virtual tables for project content search in M9+.

## D-005 targetSdk 28 to keep `exec()`; two Linux modes

- **Options:** (a) targetSdk 35 (latest) — W^X blocks `exec()` of app files,
  killing proot; (b) targetSdk 28 (Termux model) — proot works; (c) targetSdk
  35 + Rust-native shell only.
- **Choice:** (b) targetSdk 28, compileSdk 36. Sideload-only product (no Play
  constraints). Android 12+ splash still themed via values-v31.
- **Reason:** The brief demands built-in Linux with no manual setup; proot +
  a pinned Alpine rootfs is the lightest workable path, and it needs `exec()`
  on app-writable files, which targetSdk ≥ 29 blocks (W^X for untrusted
  apps). Termux ships targetSdk 28 for exactly this reason and still runs on
  current Android.
- **Fallback:** Runtime feature detection: if `exec()` is unavailable (OEM
  restrictions, future policy), the shell switches to the embedded
  Rust-native shell + QuickJS mode and `linux_status` reports which mode is
  active to the model. Mode B is always shipped.

## D-006 FFI: direct JNI with JSON boundary over UniFFI

- **Options:** (a) UniFFI (IDL, swig-like), (b) direct JNI + JSON strings,
  (c) JNA.
- **Choice:** (b).
- **Reason:** Streaming callbacks (reasoning/tool deltas at high frequency)
  are simplest as one `onEvent(String)` call; JSON keeps the exported symbol
  count tiny (~10), avoids UniFFI proc-macro churn on Android, and makes the
  host-side Runtime fully testable without a JVM.
- **Fallback:** Batch/coalesce deltas if JNI overhead shows up in budgets.

## D-007 Server: axum + hand-rolled static semantics

- **Options:** (a) tower-http ServeDir + layers, (b) hand-rolled handler on
  axum, (c) tinyhttp/embedded servers.
- **Choice:** (b).
- **Reason:** Games need exact control: HTML injection point (before
  `</body>`), single-range responses with correct 206/416 semantics, no-cache
  + ETag, directory-index fallback, WebSocket broadcast channel. tower-http's
  ServeDir fights three of those. axum gives the router + WS upgrade + graceful
  shutdown for free.
- **Fallback:** Switch multi-range/support to tower-http if a game needs it.

## D-008 UI stack: Jetpack Compose + Material 3, version pins

- **Choice:** AGP 8.13.0 (last 8.x line; AGP 9.0's built-in-Kotlin migration
  is new and riskier for CI-green-first), Kotlin 2.2.20, Gradle 8.14.2 via
  `gradle/actions/setup-gradle` (wrapper jar deliberately not committed),
  Compose BOM 2026.12.00 (material3 1.5.0), compileSdk 36 / minSdk 26 /
  targetSdk 28 (D-005), four ABI filters in one universal APK.
- **Reason:** Verified-current versions (research Dec 2026) on the
  conservative side of each frontier; CI-green beats newest-shiny.
- **Fallback:** AGP 9 migration is mechanical when the ecosystem settles.

## D-009 Rust profile: no panic=abort

- **Options:** (a) release `panic="abort"` (smaller, faster), (b) unwind.
- **Choice:** (b) unwind + `catch`-style defense at the JNI boundary.
- **Reason:** An abort inside a tokio worker kills the process mid-run and
  loses the session state the user can see; unwind degrades one task, keeps
  the log intact, and the event log makes state recoverable. LTO fat,
  codegen-units 1, strip symbols, opt-level 3 still apply.

## D-010 Launch: pure black via theme, no SplashScreen icon

- **Choice:** `android:windowBackground` black on all APIs;
  values-v31 adds `windowSplashScreenBackground` black and a transparent
  1×1 shape as `windowSplashScreenAnimatedIcon` (Android 12+ shows the system
  splash regardless of targetSdk; painting it black + transparent icon makes
  the first frame pure black, then Compose fades in).
- **Verification:** emulator screenrecord at cold start; first frame must be
  black (screenshot diff against #000000).

## D-011 Compaction: main-model structured summary, ring-threshold trigger

- **Options:** (a) rolling window truncation, (b) summarizer sub-model, (c)
  main-model structured summary with validation.
- **Choice:** (c). Fires only when the context ring crosses the user threshold
  (default 85% of the model's real window), structured JSON with required
  keys (goal/files), one strict retry, prose fallback; recent turns verbatim;
  log untouched on disk.
- **Reason:** Truncation loses critical facts silently; a second model doubles
  config surface for BYOK users. Validation + fallback bounds the failure.
- **Fallback:** If providers refuse JSON reliably, add a repair pass reusing
  the tool-arg repair machinery.

## D-012 CI topology

- **Choice:** `ci.yml` = fmt+clippy+test (fast, every push);
  `build.yml` = NDK 27.2.12479018 install + cargo-ndk 4 ABIs + assembleDebug/
  Release + artifact; `emulator.yml` = API 34 x86_64, install, connected
  tests, screenshots + screenrecord pushed to `screenshots` branch (public
  branch → inspectable without artifact auth) and artifacts;
  `release.yml` on `v*` tags. Caches: Swatinem/rust-cache, gradle cache.
  PR builds compile arm64 only; full 4-ABI matrix on main.
- **Reason:** Fast feedback first, expensive evidence second, releases third.
- **Fallback:** If runner time limits bite, split per-ABI matrix jobs.

## D-013 Release signing without committed secrets

- **Choice:** No keystore secret exists in this repo (fresh). Release APKs
  ship debug-signed, with README instructions + `release.yml` support for
  `KEYSTORE_BASE64`/`KEYSTORE_PASSWORD` secrets to produce a signed release
  the moment the owner adds them. Key material is never printed or committed.
- **Reason:** Generating and attaching a CI keystore publicly would let
  anyone sign malicious updates — strictly worse than debug-signed.

## D-014 Licensing: MIT, single file

- **Options:** (a) MIT, (b) Apache-2.0, (c) dual MIT/Apache.
- **Choice:** (a) MIT only.
- **Reason:** Simple, permissive, adequate for an app (patent-grant matters
  mostly for libraries consumed by corporations).

## D-015 HTTP client: reqwest with rustls (no OpenSSL)

- **Choice:** reqwest 0.12, `default-features = false`, features
  `json+rustls-tls+stream+gzip+blocking`; blocking client only in host tests.
- **Reason:** Cross-compiling OpenSSL for four Android ABIs is a notorious
  CI tar pit; rustls builds clean everywhere. `stream` powers SSE.

## D-016 Tool schemas and naming

- **Choice:** Short snake_case names (`read_file`, `edit_lines`), minimal
  JSON schemas, one-line descriptions, group tags; meta-tools
  (`tool_search`, `tool_enable`) load groups on demand; registry sorts
  schemas by name for stable prompt prefixes (cache hits).
- **Reason:** Every token spent on tool definitions repeats every call;
  measured cost is tracked in SPEC budgets; groups keep the default surface
  at ~17 tools while the full surface (browser, linux, mcp) stays out of
  context until enabled.
