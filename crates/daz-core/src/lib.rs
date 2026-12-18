//! daz-core: the substrate every other Daz crate builds on.
//!
//! - [`events`]: the append-only, ordered event log. The chat UI renders
//!   exclusively from this log, so what the user sees is exactly what
//!   happened, in the order it happened.
//! - [`db`]: embedded SQLite storage (WAL) for sessions, events, kv and notes.
//! - [`config`]: provider + agent settings (keys are *never* stored here —
//!   the Android shell holds them in the system Keystore and passes them
//!   transiently per call).
//! - [`accounting`]: model metadata + token/cost accounting + context ring.
//! - [`context`]: provider-neutral message building with micro-compaction
//!   (elide old tool results, strip base64, dedupe repeated reads).
//! - [`memory`]: per-session and project-level agent memory notes.

pub mod accounting;
pub mod config;
pub mod context;
pub mod db;
pub mod error;
pub mod events;
pub mod ids;
pub mod memory;
pub mod shell;

pub use error::{CoreError, CoreResult};
pub use events::{Event, EventKind};
pub use ids::SessionId;

/// Embedded game shell files, written into a fresh session project so the
/// preview is never a dead white page.
pub use shell::{SHELL_CSS, SHELL_HTML, SHELL_JS};
