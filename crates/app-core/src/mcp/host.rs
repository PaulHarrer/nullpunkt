//! Host hooks for the MCP integration.
//!
//! [`AppDispatch`] lets background endpoint tasks reach [`AppState`] and
//! [`McpState`] without any UI framework; the native app implements this
//! dispatch for its endpoint tasks.

use std::sync::Arc;

use super::{LineFuture, McpDispatch, McpState};
use crate::state::AppState;

/// Dispatches MCP lines using plain application state.
#[derive(Clone)]
pub struct AppDispatch {
    pub app: Arc<AppState>,
    pub mcp: McpState,
}

impl AppDispatch {
    pub fn new(app: Arc<AppState>, mcp: McpState) -> Self {
        Self { app, mcp }
    }
}

impl McpDispatch for AppDispatch {
    fn mcp_state(&self) -> McpState {
        self.mcp.clone()
    }

    fn handle_line(&self, line: String) -> LineFuture<'_> {
        Box::pin(async move { super::protocol::handle_line(&self.app, &self.mcp, &line).await })
    }
}
