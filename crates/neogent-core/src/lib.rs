//! Core domain types, state contracts, storage, and local scheduling for neogent.
//!
//! Dependency boundary: `neogent-core` must NOT depend on GPUI or yoagent types.

pub mod contracts;

pub use contracts::*;
