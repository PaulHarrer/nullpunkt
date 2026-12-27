//! MCP (Model Context Protocol) integration for the running Nullpunkt app.
//!
//! MCP clients (e.g. Claude Desktop, Claude Code, Codex, Grok Build, OpenCode)
//! launch `nullpunkt --mcp` ([`bridge`]), a dumb stdio bridge
//! to the running app over loopback TCP with token authentication ([`endpoint`]).
//! The app implements the MCP JSON-RPC server ([`protocol`]) and its tools
//! ([`tools`]): read-only SQL can be executed on dedicated forced-read-only
//! sessions; any SQL can be proposed to the user's window, never executed by
//! the backend.
//!
//! MCP is disabled by default and every profile must be exposed individually
//! ([`settings`]).

pub mod bridge;
pub mod endpoint;
pub mod host;
pub mod protocol;
pub mod settings;
pub mod tools;

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::{DbError, DbSession};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::dto::{McpActivity, McpClientSetup, McpStatus, McpTabSnapshot, McpUiEvent};
use endpoint::EndpointRuntime;
pub use host::AppDispatch;
use settings::McpSettingsStore;

/// Maximum number of mirrored GUI SQL tabs.
pub const MAX_TABS: usize = 200;
/// Mirrored tab SQL is truncated to this many bytes on a char boundary.
pub const MAX_TAB_SQL_BYTES: usize = 1024 * 1024;
/// Activity ring buffer capacity.
pub const MAX_ACTIVITY_ENTRIES: usize = 200;
/// SQL text in an activity entry is truncated to this many characters.
pub const MAX_ACTIVITY_SQL_CHARS: usize = 2000;
/// Upper bound for the dedicated MCP sessions' `statement_timeout`.
pub const MCP_STATEMENT_TIMEOUT_CAP_MS: u64 = 60_000;

/// Unix time in milliseconds.
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Destination for MCP UI events. Abstracted so tests can capture events
/// without a UI runtime.
pub trait McpUiSink: Send + Sync {
    fn emit(&self, event: McpUiEvent);
}

/// Future returned by [`McpDispatch::handle_line`].
pub type LineFuture<'a> = Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;

/// Dispatches one JSON-RPC line to the MCP protocol, abstracting how the
/// background connection tasks reach [`crate::state::AppState`].
pub trait McpDispatch: Clone + Send + Sync + 'static {
    fn mcp_state(&self) -> McpState;
    fn handle_line(&self, line: String) -> LineFuture<'_>;
}

/// Shared MCP runtime state, owned by the hosting UI layer.
///
/// Cheap to clone: all state lives behind an `Arc`.
#[derive(Clone)]
pub struct McpState {
    inner: Arc<Inner>,
}

struct Inner {
    settings: McpSettingsStore,
    endpoint_path: PathBuf,
    endpoint_lock: AsyncMutex<()>,
    runtime: Mutex<Option<EndpointRuntime>>,
    error: Mutex<Option<String>>,
    clients_connected: AtomicU32,
    sessions: AsyncMutex<HashMap<Uuid, Arc<dyn DbSession>>>,
    tabs: Mutex<Vec<McpTabSnapshot>>,
    ui_sink: Mutex<Option<Arc<dyn McpUiSink>>>,
    activity: Mutex<VecDeque<McpActivity>>,
    next_activity_id: AtomicU64,
}

impl McpState {
    /// Load `mcp.json` from `config_dir` and initialize empty runtime state.
    pub fn new(config_dir: &Path) -> Result<Self, DbError> {
        let settings = McpSettingsStore::load(config_dir.join("mcp.json"))?;
        let endpoint_path = config_dir.join("mcp-endpoint.json");
        Ok(Self {
            inner: Arc::new(Inner {
                settings,
                endpoint_path,
                endpoint_lock: AsyncMutex::new(()),
                runtime: Mutex::new(None),
                error: Mutex::new(None),
                clients_connected: AtomicU32::new(0),
                sessions: AsyncMutex::new(HashMap::new()),
                tabs: Mutex::new(Vec::new()),
                ui_sink: Mutex::new(None),
                activity: Mutex::new(VecDeque::new()),
                next_activity_id: AtomicU64::new(1),
            }),
        })
    }

    /// Whether MCP is enabled in `mcp.json`.
    pub fn is_enabled(&self) -> bool {
        self.inner
            .settings
            .get()
            .map(|settings| settings.enabled)
            .unwrap_or(false)
    }

    /// Exposed profile ids from `mcp.json`.
    pub(crate) fn exposed_profile_ids(&self) -> Vec<Uuid> {
        self.inner
            .settings
            .get()
            .map(|settings| settings.exposed_profile_ids)
            .unwrap_or_default()
    }

    /// Whether `profile_id` is exposed for MCP.
    pub(crate) fn is_profile_exposed(&self, profile_id: Uuid) -> bool {
        self.inner
            .settings
            .get()
            .map(|settings| settings.exposed_profile_ids.contains(&profile_id))
            .unwrap_or(false)
    }

    fn lock_error(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.inner
            .error
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn set_error(&self, error: Option<String>) {
        *self.lock_error() = error;
    }

    /// Current status snapshot.
    pub fn status(&self) -> McpStatus {
        let settings = self.inner.settings.get().unwrap_or_default();
        let listening = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some();
        let error = self.lock_error().clone();
        let clients_connected = self.inner.clients_connected.load(Ordering::SeqCst);
        let command = std::env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "nullpunkt".to_string());
        let args = vec!["--mcp".to_string()];
        let config_snippet = build_config_snippet(&command, &args);
        let client_setups = client_setups(&command, &args);
        McpStatus {
            enabled: settings.enabled,
            listening,
            clients_connected,
            exposed_profile_ids: settings.exposed_profile_ids,
            command,
            args,
            config_snippet,
            client_setups,
            error,
        }
    }

    /// Send an event to the subscribed UI channel, if any.
    pub fn emit(&self, event: McpUiEvent) {
        let sink = self
            .inner
            .ui_sink
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink.emit(event);
        }
    }

    /// Emit a fresh status event.
    pub fn emit_status(&self) {
        let status = self.status();
        self.emit(McpUiEvent::Status { status });
    }

    /// Register the UI event sink, replacing any previous one, and emit status.
    pub fn subscribe(&self, sink: Arc<dyn McpUiSink>) -> McpStatus {
        *self
            .inner
            .ui_sink
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(sink);
        self.emit_status();
        self.status()
    }

    /// Whether a UI channel is currently subscribed.
    pub(crate) fn has_ui_sink(&self) -> bool {
        self.inner
            .ui_sink
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_some()
    }

    /// Append one activity entry (ring buffer keeps the last 200) and emit it.
    pub fn record_activity(
        &self,
        tool: &str,
        connection_name: Option<String>,
        sql: Option<String>,
        ok: bool,
        message: Option<String>,
    ) -> McpActivity {
        let entry = McpActivity {
            id: self.inner.next_activity_id.fetch_add(1, Ordering::SeqCst),
            at: now_millis(),
            tool: tool.to_string(),
            connection_name,
            sql: sql.map(|sql| truncate_chars(&sql, MAX_ACTIVITY_SQL_CHARS)),
            ok,
            message,
        };
        {
            let mut guard = self
                .inner
                .activity
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            guard.push_back(entry.clone());
            while guard.len() > MAX_ACTIVITY_ENTRIES {
                guard.pop_front();
            }
        }
        self.emit(McpUiEvent::Activity {
            entry: entry.clone(),
        });
        entry
    }

    /// Snapshot of the activity ring buffer (oldest first).
    pub fn activity(&self) -> Vec<McpActivity> {
        self.inner
            .activity
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Replace the mirrored GUI SQL tabs (at most 200, SQL capped at 1 MiB).
    pub fn sync_tabs(&self, tabs: Vec<McpTabSnapshot>) {
        let stored = tabs
            .into_iter()
            .take(MAX_TABS)
            .map(|mut tab| {
                truncate_utf8_string(&mut tab.sql, MAX_TAB_SQL_BYTES);
                tab
            })
            .collect();
        *self
            .inner
            .tabs
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = stored;
    }

    /// Current mirrored tabs.
    pub(crate) fn tabs(&self) -> Vec<McpTabSnapshot> {
        self.inner
            .tabs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// Number of authenticated client connections.
    #[cfg(test)]
    pub(crate) fn clients_connected(&self) -> u32 {
        self.inner.clients_connected.load(Ordering::SeqCst)
    }

    /// Look up one mirrored tab by id.
    pub(crate) fn tab(&self, tab_id: &str) -> Option<McpTabSnapshot> {
        self.inner
            .tabs
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .find(|tab| tab.tab_id == tab_id)
            .cloned()
    }

    // -- dedicated MCP database sessions ----------------------------------

    pub(crate) async fn cached_session(&self, profile_id: Uuid) -> Option<Arc<dyn DbSession>> {
        self.inner.sessions.lock().await.get(&profile_id).cloned()
    }

    /// Insert `session` unless one is already cached; returns the existing
    /// session when another task won the race.
    pub(crate) async fn insert_session_if_absent(
        &self,
        profile_id: Uuid,
        session: Arc<dyn DbSession>,
    ) -> Option<Arc<dyn DbSession>> {
        let mut guard = self.inner.sessions.lock().await;
        if let Some(existing) = guard.get(&profile_id) {
            Some(Arc::clone(existing))
        } else {
            guard.insert(profile_id, session);
            None
        }
    }

    /// Remove the cached session if it is still the given one.
    pub(crate) async fn invalidate_session(
        &self,
        profile_id: Uuid,
        session: &Arc<dyn DbSession>,
    ) -> Option<Arc<dyn DbSession>> {
        let mut guard = self.inner.sessions.lock().await;
        let matches = guard
            .get(&profile_id)
            .is_some_and(|existing| Arc::ptr_eq(existing, session));
        if matches {
            guard.remove(&profile_id)
        } else {
            None
        }
    }

    pub(crate) async fn drop_profile_session(&self, profile_id: Uuid) {
        let removed = self.inner.sessions.lock().await.remove(&profile_id);
        if let Some(session) = removed
            && let Err(err) = session.disconnect().await
        {
            tracing::debug!(error_kind = err.kind_str(), "MCP session disconnect failed");
        }
    }

    pub(crate) async fn drop_all_sessions(&self) {
        let sessions: Vec<Arc<dyn DbSession>> = {
            let mut guard = self.inner.sessions.lock().await;
            guard.drain().map(|(_, session)| session).collect()
        };
        for session in sessions {
            if let Err(err) = session.disconnect().await {
                tracing::debug!(error_kind = err.kind_str(), "MCP session disconnect failed");
            }
        }
    }

    /// Whether a dedicated MCP session is currently cached for `profile_id`.
    #[cfg(test)]
    pub(crate) async fn has_cached_session(&self, profile_id: Uuid) -> bool {
        self.inner.sessions.lock().await.contains_key(&profile_id)
    }

    // -- profile lifecycle hooks ------------------------------------------

    /// Expose or un-expose a profile; un-exposing drops its MCP session.
    pub async fn set_profile_exposed(
        &self,
        profile_id: Uuid,
        exposed: bool,
    ) -> Result<McpStatus, DbError> {
        self.inner.settings.set_exposed(profile_id, exposed)?;
        if !exposed {
            self.drop_profile_session(profile_id).await;
        }
        self.emit_status();
        Ok(self.status())
    }

    /// Profile deletion hook: drop its MCP session and remove its exposure.
    pub async fn on_profile_deleted(&self, profile_id: Uuid) -> Result<(), DbError> {
        self.drop_profile_session(profile_id).await;
        let result = self.inner.settings.remove_profile(profile_id);
        self.emit_status();
        result.map(|_| ())
    }

    /// Profile save hook: connection parameters may have changed, so drop any
    /// cached MCP session for the profile.
    pub async fn on_profile_saved(&self, profile_id: Uuid) {
        self.drop_profile_session(profile_id).await;
    }

    // -- endpoint lifecycle ------------------------------------------------

    /// Enable/disable MCP, persisting the setting first. Enabling starts the
    /// endpoint (bind/write failures are reported via `McpStatus::error`);
    /// disabling stops the listener and drops all MCP sessions.
    pub async fn set_enabled<D: McpDispatch>(
        &self,
        dispatch: D,
        enabled: bool,
    ) -> Result<McpStatus, DbError> {
        self.inner.settings.set_enabled(enabled)?;
        if enabled {
            let _ = self.start_endpoint(dispatch).await;
        } else {
            self.stop_endpoint().await;
            self.set_error(None);
            self.drop_all_sessions().await;
        }
        self.emit_status();
        Ok(self.status())
    }

    /// Bind the loopback listener, write `mcp-endpoint.json` and start serving.
    pub async fn start_endpoint<D: McpDispatch>(&self, dispatch: D) -> Result<(), DbError> {
        let _guard = self.inner.endpoint_lock.lock().await;
        {
            let runtime = self
                .inner
                .runtime
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if runtime.is_some() {
                drop(runtime);
                self.set_error(None);
                return Ok(());
            }
        }

        let result = self.bind_and_spawn(dispatch).await;
        match &result {
            Ok(()) => self.set_error(None),
            Err(err) => self.set_error(Some(err.to_string())),
        }
        result
    }

    async fn bind_and_spawn<D: McpDispatch>(&self, dispatch: D) -> Result<(), DbError> {
        // Loopback only, never 0.0.0.0.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|err| DbError::Io(format!("failed to bind MCP endpoint: {err}")))?;
        let port = listener
            .local_addr()
            .map_err(|err| DbError::Io(format!("failed to read MCP endpoint address: {err}")))?
            .port();
        let token = endpoint::generate_token()?;
        let file = endpoint::EndpointFile {
            version: endpoint::ENDPOINT_FILE_VERSION,
            port,
            token: token.clone(),
            pid: std::process::id(),
        };
        if let Err(err) = file.write_atomic(&self.inner.endpoint_path) {
            endpoint::remove_endpoint_file(&self.inner.endpoint_path);
            return Err(err);
        }

        let token_shared = Arc::new(RwLock::new(token));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let connection_handles = Arc::new(Mutex::new(Vec::new()));
        let accept_handle = endpoint::spawn_accept_loop(
            listener,
            Arc::clone(&token_shared),
            dispatch,
            self.clone(),
            shutdown_rx,
            Arc::clone(&connection_handles),
        );
        let runtime = EndpointRuntime {
            port,
            token: token_shared,
            shutdown: shutdown_tx,
            accept_handle,
            connection_handles,
        };
        *self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(runtime);
        Ok(())
    }

    /// Stop the listener and all connections and delete `mcp-endpoint.json`.
    pub async fn stop_endpoint(&self) {
        let _guard = self.inner.endpoint_lock.lock().await;
        let runtime = self
            .inner
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if let Some(runtime) = runtime {
            let EndpointRuntime {
                shutdown,
                accept_handle,
                connection_handles,
                ..
            } = runtime;
            let _ = shutdown.send(true);
            accept_handle.abort();
            let _ = accept_handle.await;
            let handles: Vec<JoinHandle<()>> = {
                let mut guard = connection_handles
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                guard.drain(..).collect()
            };
            for handle in &handles {
                handle.abort();
            }
            for handle in handles {
                let _ = handle.await;
            }
        }
        endpoint::remove_endpoint_file(&self.inner.endpoint_path);
    }

    /// Rotate the bearer token, rewrite `mcp-endpoint.json` and abort all
    /// client connections.
    pub async fn disconnect_clients(&self) -> Result<McpStatus, DbError> {
        let _guard = self.inner.endpoint_lock.lock().await;
        let result = self.rotate_token_and_abort().await;
        match &result {
            Ok(()) => self.set_error(None),
            Err(err) => self.set_error(Some(err.to_string())),
        }
        self.emit_status();
        result?;
        Ok(self.status())
    }

    async fn rotate_token_and_abort(&self) -> Result<(), DbError> {
        let snapshot = {
            let guard = self
                .inner
                .runtime
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            guard.as_ref().map(|runtime| {
                (
                    runtime.port,
                    Arc::clone(&runtime.token),
                    Arc::clone(&runtime.connection_handles),
                )
            })
        };
        let Some((port, token_shared, connection_handles)) = snapshot else {
            return Ok(());
        };

        let new_token = endpoint::generate_token()?;
        let file = endpoint::EndpointFile {
            version: endpoint::ENDPOINT_FILE_VERSION,
            port,
            token: new_token.clone(),
            pid: std::process::id(),
        };
        file.write_atomic(&self.inner.endpoint_path)?;
        *token_shared.write().unwrap_or_else(|err| err.into_inner()) = new_token;

        let handles: Vec<JoinHandle<()>> = {
            let mut guard = connection_handles
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            guard.drain(..).collect()
        };
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }
        Ok(())
    }

    /// Remove a stale `mcp-endpoint.json` (startup when MCP is disabled).
    pub fn remove_stale_endpoint_file(&self) {
        endpoint::remove_endpoint_file(&self.inner.endpoint_path);
    }

    /// App exit: stop the endpoint, delete the endpoint file and disconnect all
    /// MCP database sessions.
    pub async fn shutdown(&self) {
        self.stop_endpoint().await;
        self.drop_all_sessions().await;
        self.set_error(None);
    }
}

fn build_config_snippet(command: &str, args: &[String]) -> String {
    let value = serde_json::json!({
        "mcpServers": {
            "nullpunkt": {
                "command": command,
                "args": args,
            }
        }
    });
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

fn shell_double_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\\\""))
}

/// Quote a TOML string: literal when it has no single quote or line break (so
/// Windows backslashes stay verbatim), otherwise an escaped basic string.
fn toml_string(value: &str) -> String {
    if !value.contains('\'') && !value.contains('\n') && !value.contains('\r') {
        format!("'{value}'")
    } else {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
            .replace('\t', "\\t");
        format!("\"{escaped}\"")
    }
}

fn build_toml_block(command: &str, args: &[String]) -> String {
    let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
    format!(
        "[mcp_servers.nullpunkt]\ncommand = {}\nargs = {args_json}",
        toml_string(command)
    )
}

fn build_opencode_snippet(command: &str, args: &[String]) -> String {
    let mut full_command = vec![command.to_string()];
    full_command.extend(args.iter().cloned());
    let value = serde_json::json!({
        "$schema": "https://opencode.ai/config.json",
        "mcp": {
            "nullpunkt": {
                "type": "local",
                "command": full_command,
                "enabled": true,
            }
        }
    });
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

/// Per-client setup instructions for registering Nullpunkt as an MCP server.
pub fn client_setups(command: &str, args: &[String]) -> Vec<McpClientSetup> {
    let quoted = shell_double_quote(command);
    let arg_tail = args.join(" ");
    let desktop_snippet = build_config_snippet(command, args);
    let codex_toml = build_toml_block(command, args);
    vec![
        McpClientSetup {
            id: "claude-code".to_string(),
            name: "Claude Code".to_string(),
            hint: "Run in a terminal (add `--scope user` to make it available in all projects)."
                .to_string(),
            snippet: format!("claude mcp add nullpunkt -- {quoted} {arg_tail}"),
        },
        McpClientSetup {
            id: "codex".to_string(),
            name: "Codex".to_string(),
            hint: "Run in a terminal, or add the TOML block to ~/.codex/config.toml.".to_string(),
            snippet: format!("codex mcp add nullpunkt -- {quoted} {arg_tail}\n\n{codex_toml}"),
        },
        McpClientSetup {
            id: "grok-build".to_string(),
            name: "Grok Build".to_string(),
            hint: "Run in a terminal (add `--scope project` to store it in the repo config)."
                .to_string(),
            snippet: format!("grok mcp add nullpunkt -- {quoted} {arg_tail}"),
        },
        McpClientSetup {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            hint: "Add to opencode.json (project) or ~/.config/opencode/opencode.json (global)."
                .to_string(),
            snippet: build_opencode_snippet(command, args),
        },
        McpClientSetup {
            id: "claude-desktop".to_string(),
            name: "Claude Desktop".to_string(),
            hint: "Add this Nullpunkt server entry to claude_desktop_config.json, then restart Claude Desktop. The file lives at %APPDATA%\\Claude\\claude_desktop_config.json on Windows and ~/Library/Application Support/Claude/claude_desktop_config.json on macOS.".to_string(),
            snippet: desktop_snippet,
        },
    ]
}

/// Truncate to at most `max_chars` Unicode scalar values.
pub(crate) fn truncate_chars(value: &str, max_chars: usize) -> String {
    if let Some((byte_index, _)) = value.char_indices().nth(max_chars) {
        value[..byte_index].to_string()
    } else {
        value.to_string()
    }
}

/// Truncate a `String` in place to at most `max_bytes` on a char boundary.
pub(crate) fn truncate_utf8_string(value: &mut String, max_bytes: usize) {
    if value.len() <= max_bytes {
        return;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_respects_scalar_boundaries() {
        assert_eq!(truncate_chars("abcdef", 3), "abc");
        assert_eq!(truncate_chars("abc", 3), "abc");
        assert_eq!(truncate_chars("äöü", 2), "äö");
    }

    #[test]
    fn truncate_utf8_respects_char_boundary() {
        let mut s = "aö".repeat(10); // 'ö' is 2 bytes
        truncate_utf8_string(&mut s, 5);
        assert!(s.len() <= 5);
        assert!(s.is_char_boundary(s.len()));
        assert_eq!(s, "aöa");
        let mut short = "abc".to_string();
        truncate_utf8_string(&mut short, 10);
        assert_eq!(short, "abc");
    }

    #[test]
    fn sync_tabs_caps_count_and_sql_size() {
        use crate::dto::McpTabSnapshot;
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let mcp = McpState::new(dir.path()).unwrap();

        let long_sql = "ä".repeat(MAX_TAB_SQL_BYTES); // 2 bytes per char
        let mut tabs: Vec<McpTabSnapshot> = (0..(MAX_TABS + 5))
            .map(|index| McpTabSnapshot {
                tab_id: format!("tab-{index}"),
                session_id: Uuid::new_v4(),
                title: format!("Query {index}"),
                sql: "SELECT 1".to_string(),
            })
            .collect();
        tabs[0].sql = long_sql;
        mcp.sync_tabs(tabs);

        let stored = mcp.tabs();
        assert_eq!(stored.len(), MAX_TABS);
        assert!(stored[0].sql.len() <= MAX_TAB_SQL_BYTES);
        assert!(stored[0].sql.is_char_boundary(stored[0].sql.len()));
        assert_eq!(stored[0].sql.len(), MAX_TAB_SQL_BYTES);
        assert!(stored.iter().all(|tab| tab.tab_id != "tab-200"));
    }

    #[test]
    fn activity_ring_buffer_keeps_last_200_and_emits() {
        use crate::dto::McpUiEvent;
        use std::sync::Mutex as StdMutex;
        use tempfile::TempDir;

        struct CaptureSink(StdMutex<Vec<McpUiEvent>>);
        impl McpUiSink for CaptureSink {
            fn emit(&self, event: McpUiEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let dir = TempDir::new().unwrap();
        let mcp = McpState::new(dir.path()).unwrap();
        let sink = Arc::new(CaptureSink(StdMutex::new(Vec::new())));
        mcp.subscribe(sink.clone());

        for _ in 0..(MAX_ACTIVITY_ENTRIES + 10) {
            mcp.record_activity(
                "tool",
                None,
                Some("x".repeat(MAX_ACTIVITY_SQL_CHARS + 50)),
                true,
                None,
            );
        }
        let activity = mcp.activity();
        assert_eq!(activity.len(), MAX_ACTIVITY_ENTRIES);
        assert_eq!(activity[0].id, 11);
        assert_eq!(
            activity[0].sql.as_ref().unwrap().chars().count(),
            MAX_ACTIVITY_SQL_CHARS
        );

        let events = sink.0.lock().unwrap();
        let activity_events = events
            .iter()
            .filter(|event| matches!(event, McpUiEvent::Activity { .. }))
            .count();
        assert_eq!(activity_events, MAX_ACTIVITY_ENTRIES + 10);
        assert!(matches!(events.first(), Some(McpUiEvent::Status { .. })));
    }

    #[test]
    fn status_builds_config_snippet_with_absolute_command() {
        let dir = tempfile::TempDir::new().unwrap();
        let mcp = McpState::new(dir.path()).unwrap();
        let status = mcp.status();
        assert!(!status.enabled);
        assert!(!status.listening);
        assert_eq!(status.clients_connected, 0);
        assert_eq!(status.args, vec!["--mcp".to_string()]);
        assert!(status.error.is_none());
        let snippet: serde_json::Value = serde_json::from_str(&status.config_snippet).unwrap();
        assert_eq!(
            snippet["mcpServers"]["nullpunkt"]["command"],
            status.command
        );
        assert_eq!(snippet["mcpServers"]["nullpunkt"]["args"][0], "--mcp");
    }

    #[test]
    fn status_lists_per_client_setup_snippets() {
        let dir = tempfile::TempDir::new().unwrap();
        let mcp = McpState::new(dir.path()).unwrap();
        let status = mcp.status();
        let ids: Vec<&str> = status
            .client_setups
            .iter()
            .map(|setup| setup.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "claude-code",
                "codex",
                "grok-build",
                "opencode",
                "claude-desktop"
            ]
        );
        for setup in &status.client_setups {
            assert!(!setup.name.is_empty(), "{} has a name", setup.id);
            assert!(!setup.hint.is_empty(), "{} has a hint", setup.id);
            if matches!(setup.id.as_str(), "claude-code" | "codex" | "grok-build") {
                // JSON escaping doubles the path's backslashes in JSON snippets.
                assert!(
                    setup.snippet.contains(&status.command),
                    "{} snippet contains the executable path",
                    setup.id
                );
            }
            assert!(
                setup.snippet.contains("--mcp"),
                "{} snippet contains --mcp",
                setup.id
            );
        }

        let find = |id: &str| {
            status
                .client_setups
                .iter()
                .find(|setup| setup.id == id)
                .unwrap()
        };
        assert!(
            find("claude-code")
                .snippet
                .starts_with("claude mcp add nullpunkt -- \"")
        );
        assert!(
            find("codex")
                .snippet
                .starts_with("codex mcp add nullpunkt -- \"")
        );
        assert!(
            find("grok-build")
                .snippet
                .starts_with("grok mcp add nullpunkt -- \"")
        );
        assert_eq!(find("claude-desktop").snippet, status.config_snippet);
        let desktop: serde_json::Value =
            serde_json::from_str(&find("claude-desktop").snippet).unwrap();
        assert_eq!(
            desktop["mcpServers"]["nullpunkt"]["command"]
                .as_str()
                .unwrap(),
            status.command
        );

        let opencode = find("opencode");
        let parsed: serde_json::Value = serde_json::from_str(&opencode.snippet).unwrap();
        assert_eq!(parsed["$schema"], "https://opencode.ai/config.json");
        assert_eq!(parsed["mcp"]["nullpunkt"]["type"], "local");
        assert_eq!(parsed["mcp"]["nullpunkt"]["enabled"], true);
        let command = parsed["mcp"]["nullpunkt"]["command"].as_array().unwrap();
        assert_eq!(command[0].as_str().unwrap(), status.command);
        assert_eq!(command[1].as_str().unwrap(), "--mcp");
    }

    #[test]
    fn client_setups_escape_windows_paths() {
        let command = r"C:\Program Files\Nullpunkt\nullpunkt.exe";
        let args = vec!["--mcp".to_string()];
        let setups = client_setups(command, &args);
        let codex = setups.iter().find(|setup| setup.id == "codex").unwrap();
        assert!(codex.snippet.starts_with(
            "codex mcp add nullpunkt -- \"C:\\Program Files\\Nullpunkt\\nullpunkt.exe\" --mcp"
        ));
        assert!(codex.snippet.contains(&format!(
            "[mcp_servers.nullpunkt]\ncommand = '{command}'\nargs = [\"--mcp\"]"
        )));

        let opencode = setups.iter().find(|setup| setup.id == "opencode").unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&opencode.snippet).unwrap();
        assert_eq!(parsed["mcp"]["nullpunkt"]["command"][0], command);

        // Paths with a single quote fall back to an escaped TOML basic string.
        let tricky = r"C:\Users\O'Brien\Nullpunkt\nullpunkt.exe";
        let toml = toml_string(tricky);
        assert!(toml.starts_with('"'));
        assert!(toml.contains(r"C:\\Users\\O'Brien\\Nullpunkt\\nullpunkt.exe"));
    }

    #[tokio::test]
    async fn enable_start_disable_removes_endpoint_file_and_drops_sessions() {
        use crate::test_support::fixture;

        let fx = fixture();
        // Bind and start with the plain app dispatch; then disable.
        let dispatch = AppDispatch {
            app: Arc::clone(&fx.state),
            mcp: fx.mcp.clone(),
        };
        let status = fx.mcp.set_enabled(dispatch, true).await.unwrap();
        assert!(status.enabled);
        assert!(status.listening);
        assert!(status.error.is_none());
        let endpoint_path = fx.dir.path().join("mcp-endpoint.json");
        assert!(endpoint_path.exists());
        let endpoint_file = endpoint::EndpointFile::read(&endpoint_path).unwrap();
        assert_eq!(endpoint_file.token.len(), 64);
        assert_ne!(endpoint_file.port, 0);

        let dispatch = AppDispatch {
            app: Arc::clone(&fx.state),
            mcp: fx.mcp.clone(),
        };
        let status = fx.mcp.set_enabled(dispatch, false).await.unwrap();
        assert!(!status.enabled);
        assert!(!status.listening);
        assert!(!endpoint_path.exists());
        assert_eq!(fx.mcp.clients_connected(), 0);
    }
}
