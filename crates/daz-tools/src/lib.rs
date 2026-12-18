//! daz-tools: the file-side toolkit the agent uses to actually build games.
//!
//! Everything is rooted at a [`fs::SessionRoot`]; path traversal outside the
//! session project is rejected. Outputs are shaped for the model: truncated
//! with explicit hints about how to read more.

pub mod fs;
pub mod map;

pub use fs::SessionRoot;
