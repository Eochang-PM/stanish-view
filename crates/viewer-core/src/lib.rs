#![forbid(unsafe_code)]

//! `viewer-core` — Layer 0 shared contracts for Studio Media Viewer.
//!
//! Pure data types, configuration, command registry, annotation model,
//! and object-safe engine/tool/bridge traits. No side effects beyond
//! path resolution, and no `unsafe` code (forbidden crate-wide).
//!
//! Dependency direction: this crate depends on nothing else in the
//! workspace (only serde / serde_json / toml / thiserror).

pub mod annotation;
pub mod color;
pub mod command;
pub mod config;
pub mod error;
pub mod media;
pub mod traits;

/// Default `schema_version` used by every persisted schema in this crate.
pub(crate) fn default_schema_version() -> u32 {
    1
}
