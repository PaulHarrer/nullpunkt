//! Application command logic over [`AppState`].
//!
//! Every UI action delegates here, so all behavior
//! (profile persistence, secret handling, session bookkeeping, cancellation,
//! clamping) is unit-testable independently of the desktop shell.
//!
//! Concurrency contract: session handles are cloned out of the session map
//! before awaiting the driver, so no lock is ever held across an await.
//! `query_cancel` and `query_execute` on the same session therefore run
//! concurrently.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use db_core::{
    AccessMode, ColumnSource, ConnectCredentials, ConnectionProfile, DbError, DbKind, DbSession,
    ExportFormat, QueryLimits, QueryOutcome, QueryRequest, RowsPage, RowsRequest, SchemaInfo,
    SecretStore, ServerInfo, TableInfo, TableRef, TableSchema,
};
use secrecy::SecretString;
use uuid::Uuid;

use crate::dto::{AppInfo, DbKindInfo, ExportResult, PasswordUpdate, SessionInfo, SessionSummary};
use crate::error::CommandError;
use crate::mcp::McpState;
use crate::sink::FileSink;
use crate::state::{AppState, SessionEntry};

// ---------------------------------------------------------------------------
// App info
// ---------------------------------------------------------------------------

/// App version plus every known database kind and whether it is available.
pub fn app_info(state: &AppState) -> AppInfo {
    let available = state.registry.available_kinds();
    let available_kinds = DbKind::ALL
        .iter()
        .map(|&kind| DbKindInfo {
            kind,
            badge: kind.badge().to_string(),
            available: available.contains(&kind),
            default_port: kind.default_port(),
        })
        .collect();
    AppInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        available_kinds,
    }
}

// ---------------------------------------------------------------------------
// Secret store helpers (blocking OS calls off the async runtime)
// ---------------------------------------------------------------------------

pub(crate) async fn secret_get(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<Option<SecretString>, CommandError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.get(profile_id))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!(
                "secret store task failed: {err}"
            )))
        })?
        .map_err(CommandError::from)
}

async fn secret_set(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
    secret: SecretString,
) -> Result<(), CommandError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.set(profile_id, &secret))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!(
                "secret store task failed: {err}"
            )))
        })?
        .map_err(CommandError::from)
}

pub(crate) async fn secret_get_ssh(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<Option<SecretString>, CommandError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.get_ssh(profile_id))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!(
                "secret store task failed: {err}"
            )))
        })?
        .map_err(CommandError::from)
}

async fn secret_set_ssh(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
    secret: SecretString,
) -> Result<(), CommandError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.set_ssh(profile_id, &secret))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!(
                "secret store task failed: {err}"
            )))
        })?
        .map_err(CommandError::from)
}

async fn secret_delete(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<(), CommandError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.delete(profile_id))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!(
                "secret store task failed: {err}"
            )))
        })?
        .map_err(CommandError::from)
}

async fn secret_delete_ssh(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<(), CommandError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.delete_ssh(profile_id))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!(
                "secret store task failed: {err}"
            )))
        })?
        .map_err(CommandError::from)
}

/// Best-effort removal of both secret slots for a profile.
async fn cleanup_profile_secrets(state: &AppState, profile_id: Uuid) {
    let _ = secret_delete(&state.secrets, profile_id).await;
    let _ = secret_delete_ssh(&state.secrets, profile_id).await;
}

pub(crate) fn ssh_tunnel_enabled(profile: &ConnectionProfile) -> bool {
    profile
        .ssh_tunnel
        .as_ref()
        .is_some_and(|tunnel| tunnel.enabled)
}

/// Apply the requested database-password and SSH-secret updates.
///
/// The two slots are independent: either update may fail or be cleared without
/// touching the other.
async fn apply_secret_updates(
    state: &AppState,
    profile_id: Uuid,
    password: PasswordUpdate,
    ssh_secret: PasswordUpdate,
) -> Result<(), CommandError> {
    match password {
        PasswordUpdate::Keep => {}
        PasswordUpdate::Set { value } => {
            let secret = SecretString::from(value);
            secret_set(&state.secrets, profile_id, secret).await?;
        }
        PasswordUpdate::Clear => {
            secret_delete(&state.secrets, profile_id).await?;
        }
    }
    match ssh_secret {
        // The SSH secret is kept even when the tunnel is disabled or removed,
        // so the user can re-enable the tunnel without re-entering it.
        PasswordUpdate::Keep => {}
        PasswordUpdate::Set { value } => {
            let secret = SecretString::from(value);
            secret_set_ssh(&state.secrets, profile_id, secret).await?;
        }
        PasswordUpdate::Clear => {
            secret_delete_ssh(&state.secrets, profile_id).await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Profiles
// ---------------------------------------------------------------------------

/// All saved profiles (no secrets).
pub fn profiles_list(state: &AppState) -> Result<Vec<ConnectionProfile>, CommandError> {
    Ok(state.profiles.list()?)
}

/// Validate and persist a profile, applying the requested password and SSH
/// secret changes.
///
/// A profile with a nil UUID gets a fresh id. A `Set` secret is moved into a
/// [`SecretString`] immediately and written only to the [`SecretStore`]; the
/// returned profile contains no secret. A `Keep` SSH secret is left untouched
/// even when the tunnel is disabled or removed.
pub async fn profile_save(
    state: &AppState,
    mcp: &McpState,
    mut profile: ConnectionProfile,
    password: PasswordUpdate,
    ssh_secret: PasswordUpdate,
) -> Result<ConnectionProfile, CommandError> {
    profile.validate()?;
    let was_new = profile.id.is_nil();
    if was_new {
        profile.id = Uuid::new_v4();
    }
    let profile_id = profile.id;
    let existed = !was_new && state.profiles.get(profile_id)?.is_some();

    if let Err(err) = apply_secret_updates(state, profile_id, password, ssh_secret).await {
        if !existed {
            cleanup_profile_secrets(state, profile_id).await;
        }
        return Err(err);
    }

    match state.profiles.upsert(profile) {
        Ok(saved) => {
            // Connection parameters may have changed; drop any cached MCP session.
            mcp.on_profile_saved(saved.id).await;
            Ok(saved)
        }
        Err(err) => {
            if !existed {
                // Best effort: never leave orphaned secrets for an unknown profile.
                cleanup_profile_secrets(state, profile_id).await;
            }
            Err(err.into())
        }
    }
}

/// Forget the recorded SSH host key for `host:port`.
///
/// Returns `true` when an entry existed and was removed so the next connection
/// re-trusts the host key (TOFU).
pub async fn ssh_forget_host_key(
    state: &AppState,
    host: String,
    port: u16,
) -> Result<bool, CommandError> {
    let known_hosts = Arc::clone(&state.known_hosts);
    tokio::task::spawn_blocking(move || known_hosts.remove(&host, port))
        .await
        .map_err(|err| {
            CommandError::from(DbError::Internal(format!("known hosts task failed: {err}")))
        })?
        .map_err(CommandError::from)
}

/// Delete a profile: disconnect its sessions, remove its keyring entry, then
/// remove it from `profiles.json` and from the MCP exposure list.
pub async fn profile_delete(
    state: &AppState,
    mcp: &McpState,
    id: Uuid,
) -> Result<(), CommandError> {
    if state.profiles.get(id)?.is_none() {
        return Err(CommandError::ProfileNotFound);
    }

    disconnect_profile_sessions(state, id).await;
    secret_delete(&state.secrets, id).await?;
    secret_delete_ssh(&state.secrets, id).await?;
    let removed = state.profiles.remove(id)?;
    if removed.is_none() {
        return Err(CommandError::ProfileNotFound);
    }
    if let Err(err) = mcp.on_profile_deleted(id).await {
        tracing::warn!(
            error_kind = err.kind_str(),
            "failed to remove MCP exposure for deleted profile"
        );
    }
    Ok(())
}

async fn disconnect_profile_sessions(state: &AppState, profile_id: Uuid) {
    let entries: Vec<SessionEntry> = {
        let mut guard = state.sessions.write().await;
        let ids: Vec<Uuid> = guard
            .iter()
            .filter(|(_, entry)| entry.profile_id == profile_id)
            .map(|(session_id, _)| *session_id)
            .collect();
        ids.into_iter()
            .filter_map(|session_id| guard.remove(&session_id))
            .collect()
    };
    for entry in entries {
        if let Err(err) = entry.session.disconnect().await {
            tracing::debug!(
                error_kind = err.kind_str(),
                "session disconnect failed during profile delete"
            );
        }
    }
}

/// Test a connection without saving anything.
///
/// Uses the explicitly provided password/SSH secret when given; otherwise
/// falls back to the stored secrets if `profile.id` belongs to a saved
/// profile. The stored SSH secret is only looked up when the tunnel is enabled.
pub async fn profile_test(
    state: &AppState,
    profile: ConnectionProfile,
    password: Option<String>,
    ssh_secret: Option<String>,
) -> Result<ServerInfo, CommandError> {
    profile.validate()?;
    let has_saved_profile = !profile.id.is_nil() && state.profiles.get(profile.id)?.is_some();
    let secret = match password {
        Some(value) => Some(SecretString::from(value)),
        None => {
            if has_saved_profile {
                secret_get(&state.secrets, profile.id).await?
            } else {
                None
            }
        }
    };
    let ssh_secret = match ssh_secret {
        Some(value) => Some(SecretString::from(value)),
        None => {
            if has_saved_profile && ssh_tunnel_enabled(&profile) {
                secret_get_ssh(&state.secrets, profile.id).await?
            } else {
                None
            }
        }
    };
    let driver = state.registry.get(profile.kind)?;
    let credentials = ConnectCredentials::new(secret.as_ref(), ssh_secret.as_ref());
    let info = driver.test_connection(&profile, credentials).await?;
    Ok(info)
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

async fn session_handle(
    state: &AppState,
    session_id: Uuid,
) -> Result<Arc<dyn DbSession>, CommandError> {
    let guard = state.sessions.read().await;
    guard
        .get(&session_id)
        .map(|entry| Arc::clone(&entry.session))
        .ok_or(CommandError::SessionNotFound)
}

/// Open a session for a saved profile using the secret from the keyring.
pub async fn session_connect(
    state: &AppState,
    profile_id: Uuid,
) -> Result<SessionInfo, CommandError> {
    let profile = state
        .profiles
        .get(profile_id)?
        .ok_or(CommandError::ProfileNotFound)?;
    profile.validate()?;
    let secret = secret_get(&state.secrets, profile_id).await?;
    // Only touch the keyring's SSH slot when the tunnel is enabled, to avoid
    // needless keyring prompts for plain connections.
    let ssh_secret = if ssh_tunnel_enabled(&profile) {
        secret_get_ssh(&state.secrets, profile_id).await?
    } else {
        None
    };
    let driver = state.registry.get(profile.kind)?;
    let credentials = ConnectCredentials::new(secret.as_ref(), ssh_secret.as_ref());
    let session = driver.connect(&profile, credentials).await?;

    let server_info = match session.server_info().await {
        Ok(info) => info,
        Err(err) => {
            let _ = session.disconnect().await;
            return Err(err.into());
        }
    };

    let session_id = Uuid::new_v4();
    let kind = session.kind();
    let access_mode = session.access_mode();
    let profile_name = profile.name.clone();
    let entry = SessionEntry {
        profile_id,
        profile_name: profile_name.clone(),
        session: Arc::clone(&session),
    };
    state.sessions.write().await.insert(session_id, entry);

    Ok(SessionInfo {
        session_id,
        profile_id,
        profile_name,
        kind,
        access_mode,
        server_info,
    })
}

/// Close and remove a session.
pub async fn session_disconnect(state: &AppState, session_id: Uuid) -> Result<(), CommandError> {
    let entry = {
        let mut guard = state.sessions.write().await;
        guard.remove(&session_id)
    }
    .ok_or(CommandError::SessionNotFound)?;
    entry.session.disconnect().await?;
    Ok(())
}

/// Lightweight summaries of all open sessions.
pub async fn sessions_list(state: &AppState) -> Vec<SessionSummary> {
    let guard = state.sessions.read().await;
    let mut list: Vec<SessionSummary> = guard
        .iter()
        .map(|(session_id, entry)| SessionSummary {
            session_id: *session_id,
            profile_id: entry.profile_id,
            profile_name: entry.profile_name.clone(),
            kind: entry.session.kind(),
            access_mode: entry.session.access_mode(),
        })
        .collect();
    list.sort_by(|a, b| {
        a.profile_name
            .cmp(&b.profile_name)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    list
}

/// Round-trip latency of `SELECT 1` in milliseconds.
pub async fn session_ping(state: &AppState, session_id: Uuid) -> Result<f64, CommandError> {
    let session = session_handle(state, session_id).await?;
    let latency = session.ping().await?;
    Ok(duration_ms(latency))
}

/// Set the session's `statement_timeout` in milliseconds (`0` disables it).
pub async fn session_set_statement_timeout(
    state: &AppState,
    session_id: Uuid,
    ms: u64,
) -> Result<(), CommandError> {
    let session = session_handle(state, session_id).await?;
    session.set_statement_timeout(ms).await?;
    Ok(())
}

/// Change the access mode of a live session at runtime.
///
/// Only halves the session; the saved profile (and therefore new sessions
/// opened from it) is not modified.
pub async fn session_set_access_mode(
    state: &AppState,
    session_id: Uuid,
    mode: AccessMode,
) -> Result<AccessMode, CommandError> {
    let session = session_handle(state, session_id).await?;
    session.set_access_mode(mode).await?;
    Ok(session.access_mode())
}

/// Disconnect every open session (called on app exit).
pub async fn disconnect_all(state: &AppState) {
    let entries: Vec<SessionEntry> = {
        let mut guard = state.sessions.write().await;
        guard.drain().map(|(_, entry)| entry).collect()
    };
    for entry in entries {
        if let Err(err) = entry.session.disconnect().await {
            tracing::debug!(
                error_kind = err.kind_str(),
                "session disconnect failed during shutdown"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Catalog browsing
// ---------------------------------------------------------------------------

pub async fn schema_list(
    state: &AppState,
    session_id: Uuid,
    include_system: bool,
) -> Result<Vec<SchemaInfo>, CommandError> {
    let session = session_handle(state, session_id).await?;
    Ok(session.list_schemas(include_system).await?)
}

pub async fn table_list(
    state: &AppState,
    session_id: Uuid,
    schema: &str,
) -> Result<Vec<TableInfo>, CommandError> {
    let session = session_handle(state, session_id).await?;
    Ok(session.list_tables(schema).await?)
}

pub async fn table_schema(
    state: &AppState,
    session_id: Uuid,
    table: &TableRef,
) -> Result<TableSchema, CommandError> {
    let session = session_handle(state, session_id).await?;
    Ok(session.get_table_schema(table).await?)
}

pub async fn table_rows(
    state: &AppState,
    session_id: Uuid,
    req: &RowsRequest,
) -> Result<RowsPage, CommandError> {
    let session = session_handle(state, session_id).await?;
    let limits = *state.limits.read().await;
    Ok(session.get_rows(req, &limits).await?)
}

// ---------------------------------------------------------------------------
// Queries
// ---------------------------------------------------------------------------

/// Execute a SQL script. The session handle is cloned out of the map and the
/// map lock is released before awaiting the driver.
pub async fn query_execute(
    state: &AppState,
    session_id: Uuid,
    req: &QueryRequest,
) -> Result<QueryOutcome, CommandError> {
    let session = session_handle(state, session_id).await?;
    let limits = *state.limits.read().await;
    Ok(session.execute_query(req, &limits).await?)
}

/// The table column behind each result column of a read statement; see
/// [`DbSession::column_sources`].
pub async fn query_column_sources(
    state: &AppState,
    session_id: Uuid,
    sql: &str,
) -> Result<Vec<Option<ColumnSource>>, CommandError> {
    let session = session_handle(state, session_id).await?;
    Ok(session.column_sources(sql).await?)
}

/// Execute one read statement with database-enforced read-only; see
/// [`DbSession::execute_read`].
pub async fn query_execute_read(
    state: &AppState,
    session_id: Uuid,
    sql: &str,
    max_rows: Option<usize>,
) -> Result<QueryOutcome, CommandError> {
    let session = session_handle(state, session_id).await?;
    let limits = *state.limits.read().await;
    Ok(session.execute_read(sql, max_rows, &limits).await?)
}

/// Cancel the running query on a session. Works while `query_execute` on the
/// same session is awaiting, because no map lock is held across that await.
pub async fn query_cancel(state: &AppState, session_id: Uuid) -> Result<(), CommandError> {
    let session = session_handle(state, session_id).await?;
    session.cancel_query().await?;
    Ok(())
}

/// Stream a query result into `path` as CSV/JSON.
///
/// On any error (query guard, database, or disk) the partial output file is
/// removed.
pub async fn query_export_to_path(
    state: &AppState,
    session_id: Uuid,
    sql: &str,
    format: ExportFormat,
    path: &Path,
) -> Result<ExportResult, CommandError> {
    let session = session_handle(state, session_id).await?;
    let mut sink = FileSink::create(path)?;
    let export_result = session.export_query(sql, format, sink.writer()).await;
    let finish_result = sink.finish();

    let output = match (export_result, finish_result) {
        (Ok(rows), Ok(())) => Ok(rows),
        (Err(err), _) => Err(CommandError::from(err)),
        (Ok(_), Err(err)) => Err(CommandError::from(err)),
    };

    match output {
        Ok(rows) => Ok(ExportResult {
            path: path.to_string_lossy().into_owned(),
            rows,
        }),
        Err(err) => {
            let _ = std::fs::remove_file(path);
            Err(err)
        }
    }
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// Clamp limits to their effective bounds.
pub fn clamp_limits(limits: QueryLimits) -> QueryLimits {
    QueryLimits {
        max_rows: limits.effective_max_rows(),
        max_cell_chars: limits.effective_max_cell_chars(),
    }
}

pub async fn settings_get(state: &AppState) -> QueryLimits {
    *state.limits.read().await
}

/// Store clamped limits and return the stored values.
pub async fn settings_set(state: &AppState, limits: QueryLimits) -> QueryLimits {
    let clamped = clamp_limits(limits);
    *state.limits.write().await = clamped;
    clamped
}

fn duration_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    use db_core::{AccessMode, HARD_MAX_ROWS, SshAuthMethod, SshTunnelConfig};
    use secrecy::ExposeSecret;

    use crate::test_support::{fixture, test_profile};

    fn ssh_tunnel(enabled: bool) -> Option<SshTunnelConfig> {
        Some(SshTunnelConfig {
            enabled,
            host: "jump.example".into(),
            port: 22,
            username: "jump".into(),
            auth: SshAuthMethod::Password,
        })
    }

    #[test]
    fn app_info_reports_version_and_kinds() {
        let fx = fixture();
        let info = app_info(&fx.state);
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.available_kinds.len(), DbKind::ALL.len());
        let pg = info
            .available_kinds
            .iter()
            .find(|k| k.kind == DbKind::Postgres)
            .unwrap();
        assert!(pg.available);
        assert_eq!(pg.badge, "PG");
        assert_eq!(pg.default_port, Some(5432));
        let my = info
            .available_kinds
            .iter()
            .find(|k| k.kind == DbKind::MySql)
            .unwrap();
        assert!(!my.available);
        assert_eq!(my.badge, "MY");
        assert_eq!(my.default_port, Some(3306));
    }

    #[test]
    fn default_registry_reports_mysql_as_available() {
        let dir = tempfile::tempdir().unwrap();
        let profiles =
            crate::profiles::ProfileStore::load(dir.path().join("profiles.json")).unwrap();
        let known_hosts = Arc::new(db_core::KnownHostsStore::in_memory());
        let registry = db_core::DriverRegistry::with_known_hosts(Arc::clone(&known_hosts));
        let secrets: Arc<dyn db_core::SecretStore> = Arc::new(db_core::MemorySecretStore::new());
        let state = AppState::with_parts(registry, profiles, secrets, known_hosts).unwrap();
        let info = app_info(&state);
        let pg = info
            .available_kinds
            .iter()
            .find(|k| k.kind == DbKind::Postgres)
            .unwrap();
        assert!(pg.available);
        let my = info
            .available_kinds
            .iter()
            .find(|k| k.kind == DbKind::MySql)
            .unwrap();
        assert!(my.available);
        assert_eq!(my.badge, "MY");
        assert_eq!(my.default_port, Some(3306));
    }

    #[tokio::test]
    async fn profile_save_assigns_id_stores_secret_and_never_persists_it() {
        let fx = fixture();
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::nil(), "local"),
            PasswordUpdate::Set {
                value: "s3cret-pw".into(),
            },
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();

        assert!(!saved.id.is_nil());
        assert_eq!(saved.name, "local");
        assert_eq!(
            fx.secrets.get(saved.id).unwrap().unwrap().expose_secret(),
            "s3cret-pw"
        );
        let raw = std::fs::read_to_string(fx.state.profiles.path()).unwrap();
        assert!(!raw.contains("s3cret-pw"));
        assert!(!raw.contains("password"));

        // Keep preserves the secret.
        let mut edited = saved.clone();
        edited.name = "local-renamed".into();
        let saved2 = profile_save(
            &fx.state,
            &fx.mcp,
            edited,
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        assert_eq!(saved2.name, "local-renamed");
        assert_eq!(
            fx.secrets.get(saved.id).unwrap().unwrap().expose_secret(),
            "s3cret-pw"
        );

        // Clear removes it.
        profile_save(
            &fx.state,
            &fx.mcp,
            saved2,
            PasswordUpdate::Clear,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        assert!(fx.secrets.get(saved.id).unwrap().is_none());
        assert_eq!(profiles_list(&fx.state).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn profile_save_keeps_db_and_ssh_secrets_independent() {
        let fx = fixture();
        let mut profile = test_profile(Uuid::new_v4(), "tunneled");
        profile.ssh_tunnel = ssh_tunnel(true);
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            profile.clone(),
            PasswordUpdate::Set {
                value: "db-pw".into(),
            },
            PasswordUpdate::Set {
                value: "ssh-pw".into(),
            },
        )
        .await
        .unwrap();
        let id = saved.id;
        assert_eq!(
            fx.secrets.get(id).unwrap().unwrap().expose_secret(),
            "db-pw"
        );
        assert_eq!(
            fx.secrets.get_ssh(id).unwrap().unwrap().expose_secret(),
            "ssh-pw"
        );

        // Keep leaves both slots untouched.
        let mut renamed = saved.clone();
        renamed.name = "renamed".into();
        profile_save(
            &fx.state,
            &fx.mcp,
            renamed.clone(),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        assert_eq!(
            fx.secrets.get(id).unwrap().unwrap().expose_secret(),
            "db-pw"
        );
        assert_eq!(
            fx.secrets.get_ssh(id).unwrap().unwrap().expose_secret(),
            "ssh-pw"
        );

        // Clearing only the SSH secret leaves the DB password alone.
        profile_save(
            &fx.state,
            &fx.mcp,
            renamed.clone(),
            PasswordUpdate::Keep,
            PasswordUpdate::Clear,
        )
        .await
        .unwrap();
        assert_eq!(
            fx.secrets.get(id).unwrap().unwrap().expose_secret(),
            "db-pw"
        );
        assert!(fx.secrets.get_ssh(id).unwrap().is_none());

        // Setting a new SSH secret is independent of the DB password.
        profile_save(
            &fx.state,
            &fx.mcp,
            renamed.clone(),
            PasswordUpdate::Keep,
            PasswordUpdate::Set {
                value: "ssh-pw-2".into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            fx.secrets.get(id).unwrap().unwrap().expose_secret(),
            "db-pw"
        );
        assert_eq!(
            fx.secrets.get_ssh(id).unwrap().unwrap().expose_secret(),
            "ssh-pw-2"
        );

        // Disabling or removing the tunnel with Keep does not delete the SSH
        // secret, so the user can re-enable the tunnel later.
        let mut disabled = renamed.clone();
        disabled.ssh_tunnel = ssh_tunnel(false);
        profile_save(
            &fx.state,
            &fx.mcp,
            disabled.clone(),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        assert_eq!(
            fx.secrets.get_ssh(id).unwrap().unwrap().expose_secret(),
            "ssh-pw-2"
        );
        disabled.ssh_tunnel = None;
        profile_save(
            &fx.state,
            &fx.mcp,
            disabled,
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        assert_eq!(
            fx.secrets.get_ssh(id).unwrap().unwrap().expose_secret(),
            "ssh-pw-2"
        );

        // Clearing the DB password leaves the SSH secret alone.
        profile_save(
            &fx.state,
            &fx.mcp,
            renamed,
            PasswordUpdate::Clear,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        assert!(fx.secrets.get(id).unwrap().is_none());
        assert_eq!(
            fx.secrets.get_ssh(id).unwrap().unwrap().expose_secret(),
            "ssh-pw-2"
        );
        // Neither secret is persisted in profiles.json.
        let raw = std::fs::read_to_string(fx.state.profiles.path()).unwrap();
        assert!(!raw.contains("ssh-pw-2"));
        assert!(!raw.contains("db-pw"));
    }

    #[tokio::test]
    async fn profile_save_rejects_invalid_profile() {
        let fx = fixture();
        let err = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "   "),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "config");
        assert!(profiles_list(&fx.state).unwrap().is_empty());
        assert!(!fx.state.profiles.path().exists());
    }

    #[tokio::test]
    async fn connect_uses_stored_secret_and_session_lifecycle_works() {
        let fx = fixture();
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "local"),
            PasswordUpdate::Set {
                value: "pw-1".into(),
            },
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();

        let info = session_connect(&fx.state, saved.id).await.unwrap();
        assert_eq!(info.profile_id, saved.id);
        assert_eq!(info.profile_name, "local");
        assert_eq!(info.kind, DbKind::Postgres);
        assert_eq!(info.access_mode, AccessMode::ReadOnly);
        assert_eq!(info.server_info.version, "16.0");
        assert_eq!(
            fx.shared.passwords_seen.lock().unwrap().as_slice(),
            &[Some("pw-1".to_string())]
        );

        let list = sessions_list(&fx.state).await;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, info.session_id);

        let ping = session_ping(&fx.state, info.session_id).await.unwrap();
        assert!((ping - 5.0).abs() < 0.001);

        let schemas = schema_list(&fx.state, info.session_id, false)
            .await
            .unwrap();
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0].name, "public");
        let schemas_all = schema_list(&fx.state, info.session_id, true).await.unwrap();
        assert_eq!(schemas_all.len(), 2);

        let tables = table_list(&fx.state, info.session_id, "public")
            .await
            .unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "users");

        let table = TableRef {
            schema: "public".into(),
            name: "users".into(),
        };
        let schema = table_schema(&fx.state, info.session_id, &table)
            .await
            .unwrap();
        assert_eq!(schema.primary_key, vec!["id".to_string()]);

        let page = table_rows(
            &fx.state,
            info.session_id,
            &RowsRequest {
                table: table.clone(),
                offset: 10,
                limit: 25,
                sort: Vec::new(),
                quick_filter: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(page.offset, 10);
        assert_eq!(page.limit, 25);

        // Empty script executes fine on the fake session.
        let outcome = query_execute(
            &fx.state,
            info.session_id,
            &QueryRequest {
                sql: "SELECT 1".into(),
                confirmed_dangerous: false,
                max_rows: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.elapsed_ms, 1.0);

        session_set_statement_timeout(&fx.state, info.session_id, 1234)
            .await
            .unwrap();
        assert_eq!(*fx.shared.timeout_ms.lock().unwrap(), Some(1234));

        session_disconnect(&fx.state, info.session_id)
            .await
            .unwrap();
        assert_eq!(*fx.shared.disconnect_count.lock().unwrap(), 1);
        assert!(matches!(
            session_ping(&fx.state, info.session_id).await,
            Err(CommandError::SessionNotFound)
        ));
        assert!(matches!(
            query_cancel(&fx.state, info.session_id).await,
            Err(CommandError::SessionNotFound)
        ));
    }

    #[tokio::test]
    async fn session_set_access_mode_toggles_live_session_only() {
        let fx = fixture();
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "local"),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        assert!(saved.read_only);

        let info = session_connect(&fx.state, saved.id).await.unwrap();
        assert_eq!(info.access_mode, AccessMode::ReadOnly);

        let mode = session_set_access_mode(&fx.state, info.session_id, AccessMode::ReadWrite)
            .await
            .unwrap();
        assert_eq!(mode, AccessMode::ReadWrite);
        assert_eq!(
            sessions_list(&fx.state).await[0].access_mode,
            AccessMode::ReadWrite
        );

        // The saved profile default is untouched.
        let profiles = profiles_list(&fx.state).unwrap();
        assert_eq!(profiles.len(), 1);
        assert!(profiles[0].read_only);

        let mode = session_set_access_mode(&fx.state, info.session_id, AccessMode::ReadOnly)
            .await
            .unwrap();
        assert_eq!(mode, AccessMode::ReadOnly);
        assert_eq!(
            sessions_list(&fx.state).await[0].access_mode,
            AccessMode::ReadOnly
        );

        // Reopening the session starts from the profile default again.
        session_disconnect(&fx.state, info.session_id)
            .await
            .unwrap();
        let reopened = session_connect(&fx.state, saved.id).await.unwrap();
        assert_eq!(reopened.access_mode, AccessMode::ReadOnly);

        assert!(matches!(
            session_set_access_mode(&fx.state, Uuid::new_v4(), AccessMode::ReadWrite).await,
            Err(CommandError::SessionNotFound)
        ));
    }

    #[tokio::test]
    async fn connect_and_session_commands_report_not_found() {
        let fx = fixture();
        let err = session_connect(&fx.state, Uuid::new_v4())
            .await
            .unwrap_err();
        assert_eq!(err.kind_str(), "profileNotFound");

        let missing = Uuid::new_v4();
        assert!(matches!(
            session_disconnect(&fx.state, missing).await,
            Err(CommandError::SessionNotFound)
        ));
        assert!(matches!(
            schema_list(&fx.state, missing, false).await,
            Err(CommandError::SessionNotFound)
        ));
        assert!(matches!(
            table_list(&fx.state, missing, "public").await,
            Err(CommandError::SessionNotFound)
        ));
        assert!(matches!(
            query_cancel(&fx.state, missing).await,
            Err(CommandError::SessionNotFound)
        ));
    }

    #[tokio::test]
    async fn profile_test_prefers_explicit_password_and_falls_back_to_stored() {
        let fx = fixture();
        let mut p = test_profile(Uuid::new_v4(), "local");

        // Unsaved profile without a password: connects without one.
        profile_test(&fx.state, p.clone(), None, None)
            .await
            .unwrap();
        assert_eq!(fx.shared.last_password(), Some(None));

        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            p.clone(),
            PasswordUpdate::Set {
                value: "stored".into(),
            },
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        p.id = saved.id;

        // Saved profile, no explicit password: uses stored secret.
        profile_test(&fx.state, p.clone(), None, None)
            .await
            .unwrap();
        assert_eq!(fx.shared.last_password(), Some(Some("stored".into())));

        // Explicit password wins.
        profile_test(&fx.state, p.clone(), Some("explicit".into()), None)
            .await
            .unwrap();
        assert_eq!(fx.shared.last_password(), Some(Some("explicit".into())));

        // Unknown id, no password: no stored lookup.
        profile_test(&fx.state, test_profile(Uuid::new_v4(), "other"), None, None)
            .await
            .unwrap();
        assert_eq!(fx.shared.last_password(), Some(None));
    }

    #[tokio::test]
    async fn profile_test_uses_explicit_ssh_secret_or_keyring_fallback() {
        let fx = fixture();
        let mut p = test_profile(Uuid::new_v4(), "tunneled");
        p.ssh_tunnel = ssh_tunnel(true);

        // Unsaved profile without an SSH secret: connects without one.
        profile_test(&fx.state, p.clone(), None, None)
            .await
            .unwrap();
        assert_eq!(fx.shared.last_ssh_secret(), Some(None));
        assert_eq!(fx.shared.last_credential_presence(), Some((false, false)));

        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            p.clone(),
            PasswordUpdate::Set {
                value: "db-pw".into(),
            },
            PasswordUpdate::Set {
                value: "ssh-stored".into(),
            },
        )
        .await
        .unwrap();
        p.id = saved.id;

        // Saved profile, no explicit SSH secret: uses the stored SSH secret.
        profile_test(&fx.state, p.clone(), None, None)
            .await
            .unwrap();
        assert_eq!(fx.shared.last_ssh_secret(), Some(Some("ssh-stored".into())));
        assert_eq!(fx.shared.last_credential_presence(), Some((true, true)));

        // Explicit SSH secret wins over the stored one.
        profile_test(&fx.state, p.clone(), None, Some("ssh-explicit".into()))
            .await
            .unwrap();
        assert_eq!(
            fx.shared.last_ssh_secret(),
            Some(Some("ssh-explicit".into()))
        );

        // A saved profile without an enabled tunnel does not load the stored
        // SSH secret.
        let mut disabled = p.clone();
        disabled.ssh_tunnel = ssh_tunnel(false);
        profile_test(&fx.state, disabled, None, None).await.unwrap();
        assert_eq!(fx.shared.last_ssh_secret(), Some(None));
        assert_eq!(fx.shared.last_credential_presence(), Some((true, false)));
    }

    #[tokio::test]
    async fn connect_passes_ssh_secret_only_when_tunnel_enabled() {
        let fx = fixture();
        let mut profile = test_profile(Uuid::new_v4(), "tunneled");
        profile.ssh_tunnel = ssh_tunnel(true);
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            profile,
            PasswordUpdate::Set {
                value: "db-pw".into(),
            },
            PasswordUpdate::Set {
                value: "ssh-pw".into(),
            },
        )
        .await
        .unwrap();

        session_connect(&fx.state, saved.id).await.unwrap();
        assert_eq!(fx.shared.last_ssh_secret(), Some(Some("ssh-pw".into())));
        assert_eq!(fx.shared.last_credential_presence(), Some((true, true)));

        // Disabling the tunnel keeps the stored secret but does not pass it.
        let mut disabled = saved.clone();
        disabled.ssh_tunnel = ssh_tunnel(false);
        profile_save(
            &fx.state,
            &fx.mcp,
            disabled,
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        session_connect(&fx.state, saved.id).await.unwrap();
        assert_eq!(fx.shared.last_ssh_secret(), Some(None));
        assert_eq!(fx.shared.last_credential_presence(), Some((true, false)));
        assert_eq!(
            fx.secrets
                .get_ssh(saved.id)
                .unwrap()
                .unwrap()
                .expose_secret(),
            "ssh-pw"
        );

        // Removing the tunnel block entirely also omits the SSH secret.
        let mut removed = saved.clone();
        removed.ssh_tunnel = None;
        profile_save(
            &fx.state,
            &fx.mcp,
            removed,
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        session_connect(&fx.state, saved.id).await.unwrap();
        assert_eq!(fx.shared.last_ssh_secret(), Some(None));
        assert_eq!(fx.shared.last_credential_presence(), Some((true, false)));
    }

    #[tokio::test]
    async fn profile_delete_disconnects_sessions_and_deletes_secrets() {
        let fx = fixture();
        let mut profile = test_profile(Uuid::new_v4(), "local");
        profile.ssh_tunnel = ssh_tunnel(true);
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            profile,
            PasswordUpdate::Set { value: "pw".into() },
            PasswordUpdate::Set {
                value: "ssh-pw".into(),
            },
        )
        .await
        .unwrap();
        let info = session_connect(&fx.state, saved.id).await.unwrap();

        profile_delete(&fx.state, &fx.mcp, saved.id).await.unwrap();
        assert!(profiles_list(&fx.state).unwrap().is_empty());
        assert!(fx.secrets.get(saved.id).unwrap().is_none());
        assert!(fx.secrets.get_ssh(saved.id).unwrap().is_none());
        assert_eq!(*fx.shared.disconnect_count.lock().unwrap(), 1);
        assert!(sessions_list(&fx.state).await.is_empty());
        assert!(matches!(
            session_ping(&fx.state, info.session_id).await,
            Err(CommandError::SessionNotFound)
        ));

        let err = profile_delete(&fx.state, &fx.mcp, saved.id)
            .await
            .unwrap_err();
        assert_eq!(err.kind_str(), "profileNotFound");
    }

    #[tokio::test]
    async fn query_cancel_works_while_query_is_in_flight() {
        let fx = fixture();
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "local"),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let info = session_connect(&fx.state, saved.id).await.unwrap();
        let session_id = info.session_id;

        let state_for_query = Arc::clone(&fx.state);
        let query = tokio::spawn(async move {
            query_execute(
                &state_for_query,
                session_id,
                &QueryRequest {
                    sql: "WAIT".into(),
                    confirmed_dangerous: false,
                    max_rows: None,
                },
            )
            .await
        });

        fx.shared.query_started.notified().await;
        query_cancel(&fx.state, session_id).await.unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(2), query)
            .await
            .unwrap()
            .unwrap();
        let err = outcome.unwrap_err();
        assert_eq!(err.kind_str(), "cancelled");
        assert!(matches!(err, CommandError::Db(DbError::Cancelled)));
    }

    #[tokio::test]
    async fn query_export_streams_to_file_and_removes_partial_on_error() {
        let fx = fixture();
        let saved = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "local"),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let info = session_connect(&fx.state, saved.id).await.unwrap();

        let path = fx.dir.path().join("export.csv");
        let result = query_export_to_path(
            &fx.state,
            info.session_id,
            "SELECT 1",
            ExportFormat::Csv,
            &path,
        )
        .await
        .unwrap();
        assert_eq!(result.rows, 1);
        assert_eq!(result.path, path.to_string_lossy());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "id,name\n1,alice\n"
        );

        fx.shared.fail_export.store(true, Ordering::SeqCst);
        let bad_path = fx.dir.path().join("bad.json");
        let err = query_export_to_path(
            &fx.state,
            info.session_id,
            "SELECT 1",
            ExportFormat::Json,
            &bad_path,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "io");
        assert!(!bad_path.exists());
    }

    #[tokio::test]
    async fn settings_are_clamped() {
        let fx = fixture();
        assert_eq!(settings_get(&fx.state).await, QueryLimits::default());

        let clamped = settings_set(
            &fx.state,
            QueryLimits {
                max_rows: 0,
                max_cell_chars: 0,
            },
        )
        .await;
        assert_eq!(
            clamped,
            QueryLimits {
                max_rows: 1,
                max_cell_chars: 1
            }
        );
        assert_eq!(settings_get(&fx.state).await, clamped);

        let clamped = settings_set(
            &fx.state,
            QueryLimits {
                max_rows: usize::MAX,
                max_cell_chars: 100,
            },
        )
        .await;
        assert_eq!(clamped.max_rows, HARD_MAX_ROWS);
        assert_eq!(clamped.max_cell_chars, 100);
    }

    #[tokio::test]
    async fn disconnect_all_closes_every_session() {
        let fx = fixture();
        let a = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "a"),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let b = profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "b"),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        session_connect(&fx.state, a.id).await.unwrap();
        session_connect(&fx.state, b.id).await.unwrap();
        assert_eq!(sessions_list(&fx.state).await.len(), 2);

        disconnect_all(&fx.state).await;
        assert!(sessions_list(&fx.state).await.is_empty());
        assert_eq!(*fx.shared.disconnect_count.lock().unwrap(), 2);
    }

    #[tokio::test]
    async fn unknown_kind_reports_unsupported() {
        let fx = fixture();
        let mut p = test_profile(Uuid::nil(), "mysql");
        p.kind = DbKind::MySql;
        let err = profile_save(
            &fx.state,
            &fx.mcp,
            p,
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();

        let err = session_connect(&fx.state, err.id).await.unwrap_err();
        assert_eq!(err.kind_str(), "unsupported");
        assert!(matches!(err, CommandError::Db(DbError::Unsupported(_))));
    }

    #[tokio::test]
    async fn profile_save_cleans_up_secrets_when_new_profile_write_fails() {
        let fx = fixture();
        let id = Uuid::new_v4();
        // Force the profile store's write to fail by making its path a directory.
        std::fs::create_dir_all(fx.state.profiles.path()).unwrap();
        let mut profile = test_profile(id, "broken");
        profile.ssh_tunnel = ssh_tunnel(true);
        let err = profile_save(
            &fx.state,
            &fx.mcp,
            profile,
            PasswordUpdate::Set {
                value: "db-pw".into(),
            },
            PasswordUpdate::Set {
                value: "ssh-pw".into(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind_str(), "io");
        assert!(fx.secrets.get(id).unwrap().is_none());
        assert!(fx.secrets.get_ssh(id).unwrap().is_none());
    }

    #[tokio::test]
    async fn ssh_forget_host_key_removes_recorded_key() {
        let fx = fixture();
        const KEY: &str =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
        let key = db_core::SshPublicKey::from_openssh(KEY).unwrap();
        fx.known_hosts
            .check_and_record("jump.example", 2222, &key)
            .unwrap();

        assert!(
            ssh_forget_host_key(&fx.state, "jump.example".into(), 2222)
                .await
                .unwrap()
        );
        assert!(
            !ssh_forget_host_key(&fx.state, "jump.example".into(), 2222)
                .await
                .unwrap()
        );
        // After forgetting, the same key is trusted as new again.
        assert_eq!(
            fx.known_hosts
                .check_and_record("jump.example", 2222, &key)
                .unwrap(),
            db_core::KnownHostStatus::NewlyTrusted
        );
    }
}
