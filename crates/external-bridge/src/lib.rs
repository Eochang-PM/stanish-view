//! `external-bridge` — Layer 1 OS integration for Studio Media Viewer.
//!
//! - [`launcher`]: external-app presets and file-manager reveal.
//! - [`watcher`]: `notify`-based file watching with 300 ms debounce.
//! - [`platform`]: Windows clipboard / file-association bridges.
//!   All `unsafe` code is confined to `src/platform/`.
//!
//! Depends only on `viewer-core` (Layer 0) plus `notify`, `png`,
//! and the `windows` crate on Windows.

pub mod launcher;
pub mod platform;
pub mod watcher;

pub use launcher::{ExternalAppLauncher, PATH_PLACEHOLDER};
pub use watcher::{FileChangeWatcher, DEFAULT_DEBOUNCE};
