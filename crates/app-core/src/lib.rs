#![forbid(unsafe_code)]
//! UI-independent application core for Nullpunkt.
//!
//! Everything here runs without a UI or desktop shell, so the native Rune UI
//! and tests share the same behavior:
//!
//! * [`state`] — shared [`state::AppState`] (driver registry, profile store,
//!   secret store, live sessions, query limits, backup state).
//! * [`profiles`] — atomic, secret-free `profiles.json` persistence.
//! * [`service`] — all command logic over `&AppState`.
//! * [`dto`] — DTOs exchanged at the UI boundary.
//! * [`error`] — [`error::CommandError`], serialized as the flat `DbErrorDto`
//!   shape plus `sessionNotFound` / `profileNotFound`.
//! * [`sink`] — streaming export file sink.
//! * [`mcp`] — loopback MCP endpoint, protocol, tools and the `--mcp` stdio
//!   bridge.
//! * [`backup`] — `pg_dump` / `pg_restore` / `psql` backup and restore jobs.

pub mod backup;
pub mod debug_seed;
pub mod dto;
pub mod error;
pub mod mcp;
pub mod profiles;
pub mod service;
pub mod sink;
pub mod state;
#[cfg(test)]
pub(crate) mod test_support;

use std::path::PathBuf;

use mcp::McpState;
use state::AppState;

/// Application identifier used for the per-user config directory. Also the
/// bundle identifier in `crates/app/rune.toml`.
pub const APP_IDENTIFIER: &str = "app.nullpunkt.client";

/// Per-user config directory: `<dirs::config_dir()>/app.nullpunkt.client`.
///
/// Stable across releases, so existing `profiles.json`, `mcp.json`,
/// `backup.json`, `known_hosts` and `mcp-endpoint.json` files keep working.
pub fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join(APP_IDENTIFIER))
}

/// Initialize tracing. Default filter: `info` (plus `nullpunkt=debug` in debug
/// builds); overridable via `RUST_LOG`.
pub fn init_logging() {
    let default_filter = if cfg!(debug_assertions) {
        "info,nullpunkt=debug"
    } else {
        "info"
    };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

/// Graceful shutdown on app exit: stop the MCP endpoint, delete its endpoint
/// file, drop all dedicated MCP sessions and disconnect every open UI session.
pub async fn shutdown(state: &AppState, mcp: &McpState) {
    mcp.shutdown().await;
    service::disconnect_all(state).await;
}
