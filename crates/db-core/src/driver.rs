//! Driver and session traits implemented by every database backend.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use secrecy::SecretString;

use crate::config::{AccessMode, ConnectionProfile, QueryLimits};
use crate::error::DbError;
use crate::export::ExportFormat;
use crate::kind::DbKind;
use crate::model::{
    ColumnSource, QueryOutcome, QueryRequest, RowsPage, RowsRequest, SchemaInfo, ServerInfo,
    TableInfo, TableRef, TableSchema,
};

/// Message of [`DbSession::execute_read`] when a transaction is open.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) const OPEN_TRANSACTION_MESSAGE: &str =
    "Commit or roll back the open transaction before sorting.";

/// The text of `sql` if it is exactly one statement that passes the read-only
/// guard, whatever the session's access mode.
#[cfg(any(feature = "postgres", feature = "mysql"))]
pub(crate) fn single_read_statement(
    sql: &str,
    dialect: crate::dialect::SqlDialect,
) -> Result<&str, DbError> {
    let spans = crate::sql_guard::split_statements_with(sql, dialect);
    let [span] = spans.as_slice() else {
        return Err(DbError::ReadOnlyViolation {
            statement_index: usize::from(spans.len() > 1),
            reason: "exactly one read statement is required".into(),
        });
    };
    crate::sql_guard::check_read_only_with(sql, dialect)?;
    Ok(span.as_str(sql))
}

/// Out-of-band credentials handed to a driver when opening or testing a
/// connection. The database password and the SSH tunnel secret (SSH password
/// or private-key passphrase) are separate and may be absent independently.
///
/// `Debug` only reports presence, never values.
#[derive(Clone, Copy, Default)]
pub struct ConnectCredentials<'a> {
    /// Database password.
    pub password: Option<&'a SecretString>,
    /// SSH password or private-key passphrase.
    pub ssh_secret: Option<&'a SecretString>,
}

impl<'a> ConnectCredentials<'a> {
    /// Credentials with both slots explicitly provided.
    pub const fn new(
        password: Option<&'a SecretString>,
        ssh_secret: Option<&'a SecretString>,
    ) -> Self {
        Self {
            password,
            ssh_secret,
        }
    }

    /// Credentials carrying only the database password.
    pub const fn password_only(password: Option<&'a SecretString>) -> Self {
        Self {
            password,
            ssh_secret: None,
        }
    }
}

impl fmt::Debug for ConnectCredentials<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectCredentials")
            .field("password", &self.password.map(|_| "<redacted>"))
            .field("ssh_secret", &self.ssh_secret.map(|_| "<redacted>"))
            .finish()
    }
}

/// Factory for sessions of one database engine.
///
/// Object-safe (used as `Arc<dyn DatabaseDriver>` in the registry).
#[async_trait]
pub trait DatabaseDriver: Send + Sync + 'static {
    /// Which engine this driver speaks.
    fn kind(&self) -> DbKind;

    /// Open a new session. Credentials are supplied out-of-band and only
    /// exposed to the driver at the point where it configures the connection.
    async fn connect(
        &self,
        profile: &ConnectionProfile,
        credentials: ConnectCredentials<'_>,
    ) -> Result<Arc<dyn DbSession>, DbError>;

    /// Connect, fetch server info and disconnect again.
    async fn test_connection(
        &self,
        profile: &ConnectionProfile,
        credentials: ConnectCredentials<'_>,
    ) -> Result<ServerInfo, DbError> {
        let session = self.connect(profile, credentials).await?;
        let info = session.server_info().await;
        let _ = session.disconnect().await;
        info
    }
}

/// One live database session (connection).
///
/// All methods take `&self` so a session can be shared (`Arc<dyn DbSession>`)
/// and `cancel_query` can be invoked from another task while
/// `execute_query` / `get_rows` is awaiting.
///
/// `export_query` writes to a synchronous `std::io::Write` sink (the CSV crate
/// and plain file writers are synchronous). Pass a buffered writer; the driver
/// flushes it before returning.
#[async_trait]
pub trait DbSession: Send + Sync + 'static {
    fn kind(&self) -> DbKind;

    /// Current access mode; can be changed with [`DbSession::set_access_mode`].
    fn access_mode(&self) -> AccessMode;

    /// Change the access mode of this live session.
    ///
    /// Does not affect the connection profile; a new session opened from the
    /// same profile starts with the profile's mode again.
    async fn set_access_mode(&self, mode: AccessMode) -> Result<(), DbError>;

    /// Server version, current database/user and access mode.
    async fn server_info(&self) -> Result<ServerInfo, DbError>;

    /// Round-trip latency of a trivial `SELECT 1`.
    async fn ping(&self) -> Result<Duration, DbError>;

    /// List schemas; system schemas are included only when `include_system`.
    async fn list_schemas(&self, include_system: bool) -> Result<Vec<SchemaInfo>, DbError>;

    /// List relations (tables, partitioned tables, views, materialized views,
    /// foreign tables) in `schema`, sorted by name.
    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError>;

    /// Columns, primary key, indexes and foreign keys of `table`.
    async fn get_table_schema(&self, table: &TableRef) -> Result<TableSchema, DbError>;

    /// Fetch one page of rows of a relation.
    async fn get_rows(&self, req: &RowsRequest, limits: &QueryLimits) -> Result<RowsPage, DbError>;

    /// Execute a SQL script (possibly multiple statements).
    ///
    /// In read-only mode every statement must pass the read-only guard. In
    /// read-write mode dangerous statements require `confirmed_dangerous`.
    async fn execute_query(
        &self,
        req: &QueryRequest,
        limits: &QueryLimits,
    ) -> Result<QueryOutcome, DbError>;

    /// For each result column of the read statement `sql`, the table column it
    /// comes from, found without executing the statement.
    ///
    /// `None` marks a column without a known source; an empty list means no
    /// sources can be determined (for example inside a transaction). `sql`
    /// must be exactly one statement that passes the read-only guard.
    async fn column_sources(&self, _sql: &str) -> Result<Vec<Option<ColumnSource>>, DbError> {
        Err(DbError::Unsupported(
            "this driver does not report column sources".into(),
        ))
    }

    /// Execute one read statement with read-only enforced by the database, even
    /// on a read-write session, so that functions called by it cannot write.
    ///
    /// Refused while a transaction is open. Cancellation, limits and
    /// truncation behave as in [`DbSession::execute_query`].
    async fn execute_read(
        &self,
        _sql: &str,
        _max_rows: Option<usize>,
        _limits: &QueryLimits,
    ) -> Result<QueryOutcome, DbError> {
        Err(DbError::Unsupported(
            "this driver does not support guarded reads".into(),
        ))
    }

    /// Run a trusted, app-generated multi-statement script without the
    /// user-SQL guardrails applied by [`DbSession::execute_query`].
    ///
    /// Not for user input: only scripts produced by the application itself
    /// (for example seed test data) may be passed here. Sessions must still
    /// refuse when read-only. Drivers that do not support scripts report
    /// [`DbError::Unsupported`].
    async fn execute_script(&self, _sql: &str) -> Result<(), DbError> {
        Err(DbError::Unsupported(
            "this driver does not support executing scripts".into(),
        ))
    }

    /// Stream the first row-returning result set of `sql` as CSV or JSON into
    /// `sink`. Returns the number of rows written.
    async fn export_query(
        &self,
        sql: &str,
        format: ExportFormat,
        sink: &mut (dyn std::io::Write + Send),
    ) -> Result<u64, DbError>;

    /// Set the session `statement_timeout` in milliseconds (`0` disables it).
    async fn set_statement_timeout(&self, ms: u64) -> Result<(), DbError>;

    /// Request cancellation of the currently running query. Must be callable
    /// concurrently with an in-flight `execute_query` / `get_rows`.
    async fn cancel_query(&self) -> Result<(), DbError>;

    /// Close the session. Idempotent; later calls on the session fail with
    /// [`DbError::Connection`] (`"session closed"`).
    async fn disconnect(&self) -> Result<(), DbError>;
}

#[cfg(all(test, any(feature = "postgres", feature = "mysql")))]
mod tests {
    use super::*;
    use crate::dialect::SqlDialect;

    #[test]
    fn single_read_statement_accepts_only_one_read() {
        for dialect in [SqlDialect::Postgres, SqlDialect::MySql] {
            assert_eq!(
                single_read_statement(" SELECT 1 ; ", dialect).unwrap(),
                "SELECT 1"
            );
            for sql in [
                "",
                "-- nothing",
                "SELECT 1; SELECT 2",
                "SELECT 1; DELETE FROM t",
                "INSERT INTO t VALUES (1)",
                "SELECT * INTO u FROM t",
                "SET @a = 1",
                "BEGIN",
            ] {
                assert!(
                    matches!(
                        single_read_statement(sql, dialect),
                        Err(DbError::ReadOnlyViolation { .. })
                    ),
                    "{sql}"
                );
            }
        }
    }
}
