#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]
#![forbid(unsafe_code)]

//! Application commands, queries, use cases, and coordinator ports.
//!
//! This layer may depend on the pure domain but never on concrete storage,
//! media, analysis, or transport adapters.

pub mod assistant;
pub mod auth;
pub mod cleanup;
pub mod cleanup_enrichment;
pub mod cleanup_sources;
pub mod context_overview;
pub mod devices;
mod error_chain;
pub mod jobs;
pub mod library;
pub mod modes;
pub mod playback;
pub mod playlists;
pub mod recovery;
pub mod sfx;

pub use error_chain::{ErrorChain, log_dependency_failure};
