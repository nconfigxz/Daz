//! daz-ffi: the Runtime that wires everything together, plus a thin JNI
//! surface (all payloads are JSON strings so the bridge stays small and
//! robust). Everything here is testable on the host; `jni.rs` only moves
//! bytes across the boundary.

pub mod device_tools;
pub mod jni;
pub mod runtime;

pub use runtime::{Runtime, RuntimeSnapshot};
