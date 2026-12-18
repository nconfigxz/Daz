//! daz-agent: the autonomous loop that turns a user's idea into a finished
//! game, talking to any BYOK provider.
//!
//! Layering: this crate owns the loop, provider streaming and tool
//! dispatch. Storage lives in daz-core; file tools live in daz-tools and are
//! wired into the registry by the FFI layer. Device tools (screenshot,
//! orientation, "play the game", ask-user) are dispatched to the Android
//! shell through a callback and awaited here.

pub mod compaction;
pub mod loop_runner;
pub mod prompt;
pub mod providers;
pub mod repair;
pub mod sse;
pub mod tools;

pub use loop_runner::{run, DeviceFn, EventSink, RunConfig, RunOutcome};
pub use providers::{AnyProvider, ChatRequest, ProviderError, StreamChunk, ToolDef};
pub use tools::ToolRegistry;
