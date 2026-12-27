//! Shared test doubles (fake driver/session and fixture) for `nullpunkt` unit
//! tests. Compiled only under `cfg(test)`.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use db_core::{
    AccessMode, ColumnInfo, ConnectCredentials, ConnectionProfile, DatabaseDriver, DbError,
    DriverRegistry, ExportWriter, KnownHostsStore, MemorySecretStore, QueryLimits, QueryOutcome,
    QueryRequest, ResultSet, SchemaInfo, SecretStore, ServerInfo, SslConfig, TableInfo, TableKind,
    TableRef, TableSchema,
};
use tempfile::TempDir;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::mcp::McpState;
use crate::profiles::ProfileStore;
use crate::state::AppState;

pub struct FakeShared {
    pub passwords_seen: Mutex<Vec<Option<String>>>,
    pub ssh_secrets_seen: Mutex<Vec<Option<String>>>,
    /// `(has_password, has_ssh_secret)` for every `connect` call.
    pub credential_presence: Mutex<Vec<(bool, bool)>>,
    pub profiles_seen: Mutex<Vec<ConnectionProfile>>,
    pub query_calls: Mutex<Vec<(QueryRequest, QueryLimits)>>,
    pub scripts: Mutex<Vec<String>>,
    pub query_outcome: Mutex<Option<QueryOutcome>>,
    pub query_error: Mutex<Option<DbError>>,
    pub connect_count: AtomicUsize,
    pub query_started: Notify,
    pub cancel_requested: Notify,
    pub disconnect_count: Mutex<usize>,
    pub fail_export: AtomicBool,
    pub timeout_ms: Mutex<Option<u64>>,
}

impl FakeShared {
    pub fn new() -> Self {
        Self {
            passwords_seen: Mutex::new(Vec::new()),
            ssh_secrets_seen: Mutex::new(Vec::new()),
            credential_presence: Mutex::new(Vec::new()),
            profiles_seen: Mutex::new(Vec::new()),
            query_calls: Mutex::new(Vec::new()),
            scripts: Mutex::new(Vec::new()),
            query_outcome: Mutex::new(None),
            query_error: Mutex::new(None),
            connect_count: AtomicUsize::new(0),
            query_started: Notify::new(),
            cancel_requested: Notify::new(),
            disconnect_count: Mutex::new(0),
            fail_export: AtomicBool::new(false),
            timeout_ms: Mutex::new(None),
        }
    }

    pub fn last_password(&self) -> Option<Option<String>> {
        self.passwords_seen.lock().unwrap().last().cloned()
    }

    pub fn last_ssh_secret(&self) -> Option<Option<String>> {
        self.ssh_secrets_seen.lock().unwrap().last().cloned()
    }

    pub fn last_credential_presence(&self) -> Option<(bool, bool)> {
        self.credential_presence.lock().unwrap().last().copied()
    }
}

pub struct FakeDriver {
    pub kind: db_core::DbKind,
    pub shared: Arc<FakeShared>,
}

#[async_trait]
impl DatabaseDriver for FakeDriver {
    fn kind(&self) -> db_core::DbKind {
        self.kind
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        credentials: ConnectCredentials<'_>,
    ) -> Result<Arc<dyn db_core::DbSession>, DbError> {
        self.shared.passwords_seen.lock().unwrap().push(
            credentials
                .password
                .map(|s| secrecy::ExposeSecret::expose_secret(s).to_string()),
        );
        self.shared.ssh_secrets_seen.lock().unwrap().push(
            credentials
                .ssh_secret
                .map(|s| secrecy::ExposeSecret::expose_secret(s).to_string()),
        );
        self.shared.credential_presence.lock().unwrap().push((
            credentials.password.is_some(),
            credentials.ssh_secret.is_some(),
        ));
        self.shared
            .profiles_seen
            .lock()
            .unwrap()
            .push(profile.clone());
        self.shared.connect_count.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(FakeSession {
            profile: profile.clone(),
            shared: Arc::clone(&self.shared),
            read_only: AtomicBool::new(profile.access_mode().is_read_only()),
        }))
    }
}

pub struct FakeSession {
    pub profile: ConnectionProfile,
    pub shared: Arc<FakeShared>,
    /// Current access mode, independent of the profile default.
    pub read_only: AtomicBool,
}

#[async_trait]
impl db_core::DbSession for FakeSession {
    fn kind(&self) -> db_core::DbKind {
        self.profile.kind
    }

    fn access_mode(&self) -> AccessMode {
        if self.read_only.load(Ordering::SeqCst) {
            AccessMode::ReadOnly
        } else {
            AccessMode::ReadWrite
        }
    }

    async fn set_access_mode(&self, mode: AccessMode) -> Result<(), DbError> {
        self.read_only.store(mode.is_read_only(), Ordering::SeqCst);
        Ok(())
    }

    async fn server_info(&self) -> Result<ServerInfo, DbError> {
        Ok(ServerInfo {
            kind: self.profile.kind,
            version: "16.0".into(),
            database: self.profile.database.clone(),
            user: self.profile.username.clone(),
            access_mode: self.access_mode(),
        })
    }

    async fn ping(&self) -> Result<Duration, DbError> {
        Ok(Duration::from_millis(5))
    }

    async fn list_schemas(&self, include_system: bool) -> Result<Vec<SchemaInfo>, DbError> {
        let mut schemas = vec![SchemaInfo {
            name: "public".into(),
            owner: Some("postgres".into()),
            is_system: false,
        }];
        if include_system {
            schemas.push(SchemaInfo {
                name: "pg_catalog".into(),
                owner: None,
                is_system: true,
            });
        }
        Ok(schemas)
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        Ok(vec![TableInfo {
            schema: schema.to_string(),
            name: "users".into(),
            kind: TableKind::Table,
            estimated_rows: Some(3),
            size_bytes: Some(8_192),
            comment: None,
        }])
    }

    async fn get_table_schema(&self, table: &TableRef) -> Result<TableSchema, DbError> {
        Ok(TableSchema {
            table: TableInfo {
                schema: table.schema.clone(),
                name: table.name.clone(),
                kind: TableKind::Table,
                estimated_rows: None,
                size_bytes: Some(8_192),
                comment: None,
            },
            columns: vec![ColumnInfo {
                ordinal: 1,
                name: "id".into(),
                data_type: "integer".into(),
                nullable: false,
                default: None,
                is_primary_key: true,
                identity: None,
                generated: None,
                comment: None,
            }],
            primary_key: vec!["id".into()],
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
        })
    }

    async fn get_rows(
        &self,
        req: &db_core::RowsRequest,
        limits: &QueryLimits,
    ) -> Result<db_core::RowsPage, DbError> {
        Ok(db_core::RowsPage {
            result: ResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
                truncated_cells: Vec::new(),
                row_count: 0,
                has_more: false,
            },
            offset: req.offset,
            limit: limits.clamp_requested_rows(Some(req.limit as usize)) as u32,
            elapsed_ms: 0.5,
        })
    }

    async fn execute_query(
        &self,
        req: &QueryRequest,
        limits: &QueryLimits,
    ) -> Result<QueryOutcome, DbError> {
        self.shared
            .query_calls
            .lock()
            .unwrap()
            .push((req.clone(), *limits));
        if req.sql == "WAIT" {
            self.shared.query_started.notify_one();
            self.shared.cancel_requested.notified().await;
            return Err(DbError::Cancelled);
        }
        if let Some(err) = self.shared.query_error.lock().unwrap().take() {
            return Err(err);
        }
        if let Some(outcome) = self.shared.query_outcome.lock().unwrap().take() {
            return Ok(outcome);
        }
        Ok(QueryOutcome {
            results: Vec::new(),
            elapsed_ms: 1.0,
        })
    }

    async fn execute_script(&self, sql: &str) -> Result<(), DbError> {
        if self.access_mode().is_read_only() {
            return Err(DbError::ReadOnlyViolation {
                statement_index: 0,
                reason: "scripts require a read-write session".into(),
            });
        }
        self.shared.scripts.lock().unwrap().push(sql.to_string());
        Ok(())
    }

    async fn export_query(
        &self,
        sql: &str,
        format: db_core::ExportFormat,
        sink: &mut (dyn Write + Send),
    ) -> Result<u64, DbError> {
        if self.shared.fail_export.load(Ordering::SeqCst) {
            sink.write_all(b"partial-data")
                .map_err(|err| DbError::Io(err.to_string()))?;
            return Err(DbError::Io("simulated export failure".into()));
        }
        if sql.is_empty() {
            return Err(DbError::InvalidInput("empty sql".into()));
        }
        let mut writer = ExportWriter::new(format, sink);
        writer.begin(&["id".to_string(), "name".to_string()])?;
        writer.write_row(&[Some("1"), Some("alice")])?;
        writer.finish()?;
        Ok(1)
    }

    async fn set_statement_timeout(&self, ms: u64) -> Result<(), DbError> {
        *self.shared.timeout_ms.lock().unwrap() = Some(ms);
        Ok(())
    }

    async fn cancel_query(&self) -> Result<(), DbError> {
        self.shared.cancel_requested.notify_one();
        Ok(())
    }

    async fn disconnect(&self) -> Result<(), DbError> {
        *self.shared.disconnect_count.lock().unwrap() += 1;
        Ok(())
    }
}

pub struct Fixture {
    pub dir: TempDir,
    pub shared: Arc<FakeShared>,
    #[allow(dead_code)]
    pub secrets: Arc<MemorySecretStore>,
    #[allow(dead_code)]
    pub known_hosts: Arc<KnownHostsStore>,
    pub state: Arc<AppState>,
    pub mcp: McpState,
}

pub fn fixture() -> Fixture {
    fixture_with_kinds(&[db_core::DbKind::Postgres])
}

/// Like [`fixture`], with fake drivers registered for PostgreSQL and
/// MySQL/MariaDB.
pub fn fixture_with_mysql() -> Fixture {
    fixture_with_kinds(&[db_core::DbKind::Postgres, db_core::DbKind::MySql])
}

fn fixture_with_kinds(kinds: &[db_core::DbKind]) -> Fixture {
    let dir = TempDir::new().unwrap();
    let profiles = ProfileStore::load(dir.path().join("profiles.json")).unwrap();
    let mcp = McpState::new(dir.path()).unwrap();
    let shared = Arc::new(FakeShared::new());
    let mut registry = DriverRegistry::new();
    for kind in kinds {
        registry.register(Arc::new(FakeDriver {
            kind: *kind,
            shared: Arc::clone(&shared),
        }));
    }
    let secrets = Arc::new(MemorySecretStore::new());
    let known_hosts = Arc::new(KnownHostsStore::in_memory());
    let state = Arc::new(
        AppState::with_parts(
            registry,
            profiles,
            Arc::clone(&secrets) as Arc<dyn SecretStore>,
            Arc::clone(&known_hosts),
        )
        .unwrap(),
    );
    Fixture {
        dir,
        shared,
        secrets,
        known_hosts,
        state,
        mcp,
    }
}

pub fn test_profile(id: Uuid, name: &str) -> ConnectionProfile {
    ConnectionProfile {
        id,
        name: name.into(),
        kind: db_core::DbKind::Postgres,
        host: "localhost".into(),
        port: 5432,
        database: "postgres".into(),
        username: "postgres".into(),
        ssl: SslConfig::default(),
        read_only: true,
        statement_timeout_ms: 30_000,
        connect_timeout_ms: 10_000,
        tab_label: None,
        tab_color: None,
        ssh_tunnel: None,
    }
}
