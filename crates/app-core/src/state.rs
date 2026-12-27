//! Shared application state, owned by whichever UI hosts the app.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use db_core::{DbSession, DriverRegistry, KnownHostsStore, QueryLimits, SecretStore};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::backup::BackupState;
use crate::error::CommandError;
use crate::profiles::ProfileStore;

/// One open database session. The session handle is an `Arc` so commands can
/// clone it out of the map and drop the map lock before awaiting the driver.
#[derive(Clone)]
pub struct SessionEntry {
    /// Profile this session was opened from.
    pub profile_id: Uuid,
    /// Profile name at connect time (for `sessions_list` without profile I/O).
    pub profile_name: String,
    /// The live driver session.
    pub session: Arc<dyn DbSession>,
}

/// State shared by all UI commands.
pub struct AppState {
    pub registry: DriverRegistry,
    pub profiles: ProfileStore,
    pub secrets: Arc<dyn SecretStore>,
    /// Known SSH host keys for the SSH tunnels (TOFU store).
    pub known_hosts: Arc<KnownHostsStore>,
    /// Open sessions keyed by session id.
    pub sessions: RwLock<HashMap<Uuid, SessionEntry>>,
    /// Global query limits applied to `table_rows` and `query_execute`.
    pub limits: RwLock<QueryLimits>,
    /// Backup/restore settings, picked-file tokens and running jobs.
    pub backup: BackupState,
}

impl AppState {
    /// Production constructor: defaults registry, `profiles.json` in
    /// `config_dir`, and the given secret store.
    pub fn new(config_dir: &Path, secrets: Arc<dyn SecretStore>) -> Result<Self, CommandError> {
        let profiles = ProfileStore::load(config_dir.join("profiles.json"))?;
        let known_hosts = Arc::new(KnownHostsStore::file(config_dir.join("known_hosts"))?);
        let registry = DriverRegistry::with_known_hosts(Arc::clone(&known_hosts));
        Self::with_parts(registry, profiles, secrets, known_hosts)
    }

    /// Explicit constructor for tests (custom registry/store). `backup.json`
    /// is loaded from the profiles file's directory.
    pub fn with_parts(
        registry: DriverRegistry,
        profiles: ProfileStore,
        secrets: Arc<dyn SecretStore>,
        known_hosts: Arc<KnownHostsStore>,
    ) -> Result<Self, CommandError> {
        let config_dir = profiles
            .path()
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let backup = BackupState::new(config_dir)?;
        Ok(Self {
            registry,
            profiles,
            secrets,
            known_hosts,
            sessions: RwLock::new(HashMap::new()),
            limits: RwLock::new(QueryLimits::default()),
            backup,
        })
    }
}
