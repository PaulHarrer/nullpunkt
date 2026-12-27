#![forbid(unsafe_code)]
//! # Nullpunkt db-core
//!
//! UI-independent database core for Nullpunkt: connection profiles, driver and
//! session traits, catalog/query DTOs, export writers, SQL guardrails and the
//! PostgreSQL and MySQL/MariaDB drivers.
//!
//! Nothing in this crate depends on a UI toolkit or OpenSSL. The
//! PostgreSQL driver (`postgres` feature) and the MySQL/MariaDB driver
//! (`mysql` feature) both use `rustls` with the `ring` provider.
//!
//! ## Security model (summary)
//!
//! * Read-only is the default for [`ConnectionProfile`]s. A read-only session
//!   enforces it twice: the database session is opened with
//!   `default_transaction_read_only = on`, and every user query must pass
//!   [`sql_guard::check_read_only`] (deny-by-default allowlist of pure reads).
//! * Read-write sessions require `confirmed_dangerous` for `DROP`, `TRUNCATE`
//!   and `DELETE`/`UPDATE` without `WHERE` (`sql_guard::detect_dangers`).
//! * Passwords live only in a [`secrecy::SecretString`] handed to
//!   [`DatabaseDriver::connect`]; profiles, errors and logs never contain them.
//!
//! See `docs/ARCHITECTURE.md` for the detailed design.

pub mod config;
pub mod dialect;
pub mod driver;
pub mod error;
pub mod export;
pub mod ident;
pub mod kind;
pub mod model;
#[cfg(feature = "mysql")]
pub mod mysql;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod registry;
mod rows_sql;
pub mod secrets;
mod sort_sql;
pub mod sql_guard;
#[cfg(feature = "ssh")]
pub mod ssh;

pub use config::{
    AccessMode, ConnectionProfile, DEFAULT_CONNECT_TIMEOUT_MS, DEFAULT_MAX_CELL_CHARS,
    DEFAULT_MAX_ROWS, DEFAULT_STATEMENT_TIMEOUT_MS, HARD_MAX_ROWS, QueryLimits, SshAuthMethod,
    SshTunnelConfig, SslConfig, SslMode, TabColor,
};
pub use dialect::SqlDialect;
pub use driver::{ConnectCredentials, DatabaseDriver, DbSession};
pub use error::{DbError, DbErrorDto};
pub use export::{ExportFormat, ExportWriter};
pub use ident::{escape_like, quote_ident};
pub use kind::DbKind;
pub use model::{
    ColumnInfo, ColumnSource, ForeignKeyInfo, IndexInfo, QueryOutcome, QueryRequest, ResultColumn,
    ResultSet, RowsPage, RowsRequest, SchemaInfo, ServerInfo, SortDirection, SortSpec,
    StatementResult, TableInfo, TableKind, TableRef, TableSchema,
};
#[cfg(feature = "mysql")]
pub use mysql::{MySqlDriver, MySqlSession};
#[cfg(feature = "postgres")]
pub use postgres::{PgDriver, PgSession};
pub use registry::DriverRegistry;
pub use rows_sql::editor_rows_sql;
#[cfg(feature = "keyring")]
pub use secrets::KeyringStore;
pub use secrets::{MemorySecretStore, SecretStore};
pub use sort_sql::{SortTermInfo, SqlEdit, statement_sort, toggle_statement_sort};
pub use sql_guard::{
    Danger, DangerKind, StatementKind, StatementSpan, check_read_only, check_read_only_with,
    classify, classify_with, detect_dangers, detect_dangers_with, split_statements,
    split_statements_with,
};
#[cfg(feature = "ssh")]
pub use ssh::{KnownHostStatus, KnownHostsStore, SshPublicKey, SshTunnel};
