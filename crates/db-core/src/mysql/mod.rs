//! MySQL/MariaDB driver built on `mysql_async` with `rustls` (`ring` provider).
//!
//! # Security layers
//!
//! 1. **Database-enforced read-only**: read-only sessions run
//!    `SET SESSION TRANSACTION READ ONLY`; read-write sessions run
//!    `SET SESSION TRANSACTION READ WRITE`.
//! 2. **SQL guard before every user query** (`execute_query`, `export_query`):
//!    in read-only mode [`sql_guard::check_read_only_with`] rejects everything
//!    that is not a pure MySQL read. In read-write mode
//!    [`sql_guard::detect_dangers_with`] requires `confirmed_dangerous` for
//!    `DROP`, `TRUNCATE`, and `DELETE`/`UPDATE` without `WHERE`.
//! 3. **Secrets**: the password is taken from a [`secrecy::SecretString`] and
//!    placed directly into a programmatically built `Opts` (never a URL);
//!    errors and logs never contain it.

mod introspect;
mod types;

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use mysql_async::prelude::Queryable;
use mysql_async::{
    Conn, DriverError, Error as MyError, IoError, Opts, OptsBuilder, Params, Row, SslOpts, Value,
};
use secrecy::{ExposeSecret, SecretString};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::config::{AccessMode, ConnectionProfile, QueryLimits, SslConfig, SslMode};
use crate::dialect::SqlDialect;
use crate::driver::{
    ConnectCredentials, DatabaseDriver, DbSession, OPEN_TRANSACTION_MESSAGE, single_read_statement,
};
use crate::error::DbError;
use crate::export::{ExportFormat, ExportWriter};
use crate::kind::DbKind;
use crate::model::{
    ColumnSource, QueryOutcome, QueryRequest, ResultColumn, ResultSet, RowsPage, RowsRequest,
    SchemaInfo, ServerInfo, StatementResult, TableInfo, TableRef, TableSchema,
};
use crate::rows_sql::{filter_pattern, filter_predicate, order_by_parts};
use crate::sql_guard::lexer::{TokenKind, has_executable_marker, tokenize_with};
use crate::sql_guard::{self, DangerKind};
use crate::ssh::{KnownHostsStore, SshTunnel};

const MYSQL_DIALECT: SqlDialect = SqlDialect::MySql;

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

fn is_cancel_code(code: u16) -> bool {
    // ER_QUERY_INTERRUPTED (MySQL/MariaDB), ER_QUERY_TIMEOUT (MySQL
    // max_execution_time) and ER_STATEMENT_TIMEOUT (MariaDB max_statement_time).
    matches!(code, 1317 | 3024 | 1969)
}

fn is_auth_code(code: u16) -> bool {
    // ER_DBACCESS_DENIED_ERROR, ER_ACCESS_DENIED_ERROR, ER_ACCESS_DENIED_NO_PASSWORD_ERROR
    matches!(code, 1044 | 1045 | 1698)
}

/// Map a `mysql_async` error onto [`DbError`].
///
/// Cancellation/timeout server errors (`1317`, `3024`, MySQL; `1969`, MariaDB)
/// become [`DbError::Cancelled`] when we requested the cancel, otherwise
/// [`DbError::Timeout`].
fn map_mysql_error(err: &MyError, cancel_requested: Option<&AtomicBool>) -> DbError {
    match err {
        MyError::Server(server) => {
            if is_cancel_code(server.code) {
                let cancelled =
                    cancel_requested.is_some_and(|flag| flag.swap(false, Ordering::SeqCst));
                return if cancelled {
                    DbError::Cancelled
                } else {
                    DbError::Timeout
                };
            }
            let detail = format!(
                "{} (MySQL error {}, SQLSTATE {})",
                server.message, server.code, server.state
            );
            if is_auth_code(server.code) {
                return DbError::Connection(format!("authentication failed: {detail}"));
            }
            DbError::Database {
                message: detail,
                code: (!server.state.is_empty()).then(|| server.state.clone()),
                detail: None,
                hint: None,
                position: None,
            }
        }
        MyError::Driver(driver) => match driver {
            DriverError::ConnectionClosed => DbError::Connection("connection closed".into()),
            DriverError::NoClientSslFlagFromServer => {
                DbError::Tls("server does not support TLS".into())
            }
            other => DbError::Connection(other.to_string()),
        },
        MyError::Io(io) => match io {
            IoError::Tls(tls) => DbError::Tls(tls.to_string()),
            IoError::Io(io) => DbError::Connection(io.to_string()),
        },
        MyError::Other(other) => {
            let text = other.to_string();
            let lower = text.to_ascii_lowercase();
            if lower.contains("tls") || lower.contains("certificate") || lower.contains("handshake")
            {
                DbError::Tls(text)
            } else {
                DbError::Connection(text)
            }
        }
        MyError::Url(url) => DbError::Config(url.to_string()),
    }
}

fn map_connect_error(err: &MyError) -> DbError {
    map_mysql_error(err, None)
}

// ---------------------------------------------------------------------------
// TLS settings
// ---------------------------------------------------------------------------

/// Pure, testable TLS policy derived from a profile's [`SslConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct SslSettings {
    use_tls: bool,
    allow_plain_fallback: bool,
    accept_invalid_certs: bool,
    skip_domain_validation: bool,
    root_cert_path: Option<PathBuf>,
    disable_builtin_roots: bool,
}

/// Map an [`SslMode`] onto mysql_async/rustls settings, mirroring the
/// PostgreSQL driver's semantics:
///
/// | `SslMode`    | TLS | plain fallback | cert check                      |
/// |--------------|-----|----------------|---------------------------------|
/// | `Disable`    | no  | n/a            | plaintext                       |
/// | `Prefer`     | yes | if server lacks TLS | encryption only            |
/// | `Require`    | yes | no             | encryption only                 |
/// | `VerifyCa`   | yes | no             | chain verified, name ignored    |
/// | `VerifyFull` | yes | no             | chain and hostname verified     |
fn ssl_settings_for(config: &SslConfig) -> SslSettings {
    match config.mode {
        SslMode::Disable => SslSettings {
            use_tls: false,
            allow_plain_fallback: false,
            accept_invalid_certs: false,
            skip_domain_validation: false,
            root_cert_path: None,
            disable_builtin_roots: false,
        },
        SslMode::Prefer => SslSettings {
            use_tls: true,
            allow_plain_fallback: true,
            accept_invalid_certs: true,
            skip_domain_validation: true,
            root_cert_path: None,
            disable_builtin_roots: false,
        },
        SslMode::Require => SslSettings {
            use_tls: true,
            allow_plain_fallback: false,
            accept_invalid_certs: true,
            skip_domain_validation: true,
            root_cert_path: None,
            disable_builtin_roots: false,
        },
        SslMode::VerifyCa => SslSettings {
            use_tls: true,
            allow_plain_fallback: false,
            accept_invalid_certs: false,
            skip_domain_validation: true,
            root_cert_path: config.root_cert_path.clone(),
            disable_builtin_roots: config.root_cert_path.is_some(),
        },
        SslMode::VerifyFull => SslSettings {
            use_tls: true,
            allow_plain_fallback: false,
            accept_invalid_certs: false,
            skip_domain_validation: false,
            root_cert_path: config.root_cert_path.clone(),
            disable_builtin_roots: config.root_cert_path.is_some(),
        },
    }
}

fn build_ssl_opts(settings: &SslSettings, hostname_override: Option<&str>) -> Option<SslOpts> {
    if !settings.use_tls {
        return None;
    }
    let mut ssl = SslOpts::default()
        .with_danger_accept_invalid_certs(settings.accept_invalid_certs)
        .with_danger_skip_domain_validation(settings.skip_domain_validation)
        .with_disable_built_in_roots(settings.disable_builtin_roots);
    if let Some(path) = &settings.root_cert_path {
        ssl = ssl.with_root_certs(vec![path.clone().into()]);
    }
    if let Some(host) = hostname_override {
        ssl = ssl.with_danger_tls_hostname_override(Some(host.to_string()));
    }
    Some(ssl)
}

// ---------------------------------------------------------------------------
// Connection options
// ---------------------------------------------------------------------------

/// Everything needed to open (or re-open, for cancellation) the MySQL
/// connection. `password` is a [`SecretString`]; `Debug` is not derived.
#[derive(Clone)]
struct ConnectSpec {
    connect_host: String,
    connect_port: u16,
    tls_hostname_override: Option<String>,
    username: String,
    password: Option<SecretString>,
    database: String,
    ssl: SslSettings,
    timeout_ms: u64,
}

fn build_opts(spec: &ConnectSpec, use_tls: bool) -> Opts {
    let db_name: Option<String> = if spec.database.is_empty() {
        None
    } else {
        Some(spec.database.clone())
    };
    let mut builder = OptsBuilder::default()
        .ip_or_hostname(spec.connect_host.clone())
        .tcp_port(spec.connect_port)
        .user(Some(spec.username.clone()))
        .pass(
            spec.password
                .as_ref()
                .map(|secret| secret.expose_secret().to_string()),
        )
        .db_name(db_name)
        .prefer_socket(false)
        .tcp_nodelay(true)
        .init(vec!["SET NAMES utf8mb4".to_string()]);
    if use_tls {
        builder = builder.ssl_opts(build_ssl_opts(
            &spec.ssl,
            spec.tls_hostname_override.as_deref(),
        ));
    }
    builder.into()
}

enum AttemptError {
    Timeout(Duration),
    MySql(MyError),
}

impl AttemptError {
    fn into_db_error(self) -> DbError {
        match self {
            AttemptError::Timeout(limit) => DbError::Connection(format!(
                "connection timed out after {} ms",
                limit.as_millis()
            )),
            AttemptError::MySql(err) => map_connect_error(&err),
        }
    }
}

async fn attempt_connect(spec: &ConnectSpec, use_tls: bool) -> Result<Conn, AttemptError> {
    let opts = build_opts(spec, use_tls);
    let future = Conn::new(opts);
    if spec.timeout_ms > 0 {
        let limit = Duration::from_millis(spec.timeout_ms);
        match tokio::time::timeout(limit, future).await {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(err)) => Err(AttemptError::MySql(err)),
            Err(_) => Err(AttemptError::Timeout(limit)),
        }
    } else {
        future.await.map_err(AttemptError::MySql)
    }
}

fn is_server_lacks_tls(err: &MyError) -> bool {
    matches!(err, MyError::Driver(DriverError::NoClientSslFlagFromServer))
}

async fn connect_spec(spec: &ConnectSpec) -> Result<Conn, DbError> {
    match attempt_connect(spec, spec.ssl.use_tls).await {
        Ok(conn) => Ok(conn),
        Err(AttemptError::MySql(err))
            if spec.ssl.allow_plain_fallback && is_server_lacks_tls(&err) =>
        {
            match attempt_connect(spec, false).await {
                Ok(conn) => Ok(conn),
                Err(failure) => Err(failure.into_db_error()),
            }
        }
        Err(failure) => Err(failure.into_db_error()),
    }
}

// ---------------------------------------------------------------------------
// Local TCP forwarder for SSH tunnels
// ---------------------------------------------------------------------------

/// Forwards `127.0.0.1:<local_port>` connections through an SSH `direct-tcpip`
/// channel to the database endpoint. `mysql_async` only dials TCP sockets, so
/// the tunnel needs a local listener; it is bound to loopback only and aborted
/// when dropped.
struct TunnelForwarder {
    local_port: u16,
    task: JoinHandle<()>,
}

impl TunnelForwarder {
    async fn start(
        tunnel: Arc<SshTunnel>,
        target_host: String,
        target_port: u16,
    ) -> Result<Self, DbError> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|err| {
            DbError::SshConnect(format!("cannot bind local tunnel listener: {err}"))
        })?;
        let local_port = listener
            .local_addr()
            .map_err(|err| {
                DbError::SshConnect(format!("cannot determine local tunnel port: {err}"))
            })?
            .port();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    break;
                };
                let tunnel = Arc::clone(&tunnel);
                let host = target_host.clone();
                tokio::spawn(async move {
                    match tunnel.open_stream(&host, target_port).await {
                        Ok(mut remote) => {
                            let _ = tokio::io::copy_bidirectional(&mut socket, &mut remote).await;
                        }
                        Err(err) => {
                            tracing::debug!(
                                error_kind = err.kind_str(),
                                "SSH tunnel channel to MySQL failed"
                            );
                        }
                    }
                });
            }
        });
        Ok(Self { local_port, task })
    }

    fn local_port(&self) -> u16 {
        self.local_port
    }
}

impl Drop for TunnelForwarder {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

/// The MySQL/MariaDB [`DatabaseDriver`].
#[derive(Clone, Debug)]
pub struct MySqlDriver {
    known_hosts: Arc<KnownHostsStore>,
}

impl MySqlDriver {
    /// Create a driver whose SSH tunnels verify jump-host keys against
    /// `known_hosts` (TOFU).
    pub fn new(known_hosts: Arc<KnownHostsStore>) -> Self {
        Self { known_hosts }
    }
}

#[async_trait]
impl DatabaseDriver for MySqlDriver {
    fn kind(&self) -> DbKind {
        DbKind::MySql
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        credentials: ConnectCredentials<'_>,
    ) -> Result<Arc<dyn DbSession>, DbError> {
        profile.validate()?;
        let ssl = ssl_settings_for(&profile.ssl);
        let timeout = (profile.connect_timeout_ms > 0)
            .then(|| Duration::from_millis(profile.connect_timeout_ms));

        let mut tunnel: Option<Arc<SshTunnel>> = None;
        let mut forwarder: Option<Arc<TunnelForwarder>> = None;
        let (connect_host, connect_port, tls_hostname_override) = if let Some(tunnel_config) =
            profile.ssh_tunnel.as_ref().filter(|tunnel| tunnel.enabled)
        {
            let ssh = Arc::new(
                SshTunnel::connect(
                    tunnel_config,
                    credentials.ssh_secret,
                    self.known_hosts.as_ref(),
                    timeout,
                )
                .await?,
            );
            let forward =
                match TunnelForwarder::start(Arc::clone(&ssh), profile.host.clone(), profile.port)
                    .await
                {
                    Ok(forward) => Arc::new(forward),
                    Err(err) => {
                        let _ = ssh.close().await;
                        return Err(err);
                    }
                };
            let local_port = forward.local_port();
            forwarder = Some(forward);
            tunnel = Some(ssh);
            (
                "127.0.0.1".to_string(),
                local_port,
                Some(profile.host.clone()),
            )
        } else {
            (profile.host.clone(), profile.port, None)
        };

        let spec = ConnectSpec {
            connect_host,
            connect_port,
            tls_hostname_override,
            username: profile.username.clone(),
            password: credentials.password.cloned(),
            database: profile.database.clone(),
            ssl,
            timeout_ms: profile.connect_timeout_ms,
        };

        let conn = match connect_spec(&spec).await {
            Ok(conn) => conn,
            Err(err) => {
                drop(forwarder.take());
                if let Some(tunnel) = &tunnel {
                    let _ = tunnel.close().await;
                }
                return Err(err);
            }
        };

        MySqlSession::start(profile, conn, tunnel, forwarder, spec).await
    }
}

// ---------------------------------------------------------------------------
// Helpers shared with introspection
// ---------------------------------------------------------------------------

/// Execute a small internal query and return all cells as text.
pub(crate) async fn query_rows(
    conn: &mut Conn,
    sql: &str,
    params: Vec<Value>,
) -> Result<Vec<Vec<Option<String>>>, MyError> {
    let rows: Vec<Row> = if params.is_empty() {
        conn.query(sql).await?
    } else {
        conn.exec(sql, Params::Positional(params)).await?
    };
    Ok(rows.iter().map(types::row_cells).collect())
}

// ---------------------------------------------------------------------------
// Session helpers
// ---------------------------------------------------------------------------

fn truncation_index(text: &str, max_chars: usize) -> Option<usize> {
    text.char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| byte_idx)
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn is_mariadb_version(version: &str) -> bool {
    version.to_ascii_lowercase().contains("mariadb")
}

fn server_version_text(raw: &str) -> String {
    if is_mariadb_version(raw) && !raw.contains("MariaDB") {
        format!("{raw} (MariaDB)")
    } else {
        raw.to_string()
    }
}

/// Format milliseconds as MariaDB `max_statement_time` seconds (decimal, no
/// scientific notation).
fn seconds_string(ms: u64) -> String {
    if ms == 0 {
        return "0".to_string();
    }
    let whole = ms / 1000;
    let fraction = ms % 1000;
    if fraction == 0 {
        whole.to_string()
    } else {
        let fraction = format!("{fraction:03}");
        let trimmed = fraction.trim_end_matches('0');
        format!("{whole}.{trimmed}")
    }
}

/// Statement applying `statement_timeout` for the detected server flavour.
fn statement_timeout_sql(is_mariadb: bool, ms: u64) -> String {
    if is_mariadb {
        format!("SET SESSION max_statement_time = {}", seconds_string(ms))
    } else {
        format!("SET SESSION max_execution_time = {ms}")
    }
}

fn access_mode_sql(mode: AccessMode) -> &'static str {
    if mode.is_read_only() {
        "SET SESSION TRANSACTION READ ONLY"
    } else {
        "SET SESSION TRANSACTION READ WRITE"
    }
}

fn command_tag(leading: &[String], rows: u64) -> String {
    let first = leading.first().map(String::as_str).unwrap_or("OK");
    match first {
        "INSERT" => format!("INSERT 0 {rows}"),
        "UPDATE" | "DELETE" | "REPLACE" | "MERGE" => format!("{first} {rows}"),
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" | "GRANT" | "REVOKE" | "COMMENT" => {
            match leading.get(1) {
                Some(second) => format!("{first} {second}"),
                None => first.to_string(),
            }
        }
        _ => first.to_string(),
    }
}

fn rows_affected_for(first: &str, rows: u64) -> Option<u64> {
    match first {
        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "MERGE" => Some(rows),
        _ => None,
    }
}

/// State collected while draining one result set.
struct RowBatch {
    max_rows: usize,
    max_cell_chars: usize,
    rows: Vec<Vec<Option<String>>>,
    truncated: Vec<[u32; 2]>,
    has_more: bool,
}

impl RowBatch {
    fn new(max_rows: usize, max_cell_chars: usize) -> Self {
        Self {
            max_rows,
            max_cell_chars,
            rows: Vec::new(),
            truncated: Vec::new(),
            has_more: false,
        }
    }

    fn push_row(&mut self, cells: impl IntoIterator<Item = Option<String>>) {
        if self.rows.len() >= self.max_rows {
            self.has_more = true;
            return;
        }
        let row_index = self.rows.len() as u32;
        let mut stored: Vec<Option<String>> = Vec::new();
        for (col_idx, cell) in cells.into_iter().enumerate() {
            match cell {
                None => stored.push(None),
                Some(mut text) => match truncation_index(&text, self.max_cell_chars) {
                    Some(byte_idx) => {
                        text.truncate(byte_idx);
                        self.truncated.push([row_index, col_idx as u32]);
                        stored.push(Some(text));
                    }
                    None => stored.push(Some(text)),
                },
            }
        }
        self.rows.push(stored);
    }

    fn finish(self, columns: Vec<ResultColumn>) -> ResultSet {
        let row_count = self.rows.len() as u64;
        ResultSet {
            columns,
            rows: self.rows,
            truncated_cells: self.truncated,
            row_count,
            has_more: self.has_more,
        }
    }
}

/// Build the parameterised `SELECT` used by `get_rows`.
///
/// Identifiers are quoted with MySQL backticks; quick-filter pattern, limit and
/// offset are bound parameters.
fn build_rows_sql(
    schema: &str,
    table: &str,
    columns: &[String],
    primary_key: &[String],
    req: &RowsRequest,
    limit: u32,
) -> Result<(String, Vec<Value>), DbError> {
    let mut select_parts = Vec::with_capacity(columns.len());
    for column in columns {
        select_parts.push(format!("t.{}", MYSQL_DIALECT.quote_ident(column)?));
    }
    let mut sql = format!(
        "SELECT {} FROM {} AS t",
        select_parts.join(", "),
        MYSQL_DIALECT.quote_qualified(schema, table)?
    );
    let mut params: Vec<Value> = Vec::new();

    if let Some(pattern) = filter_pattern(req) {
        let predicate = filter_predicate(MYSQL_DIALECT, columns, "?")?;
        params.push(Value::Bytes(pattern.into_bytes()));
        let _ = write!(sql, " WHERE {predicate}");
    }

    for spec in &req.sort {
        if !columns.iter().any(|column| column == &spec.column) {
            return Err(DbError::InvalidInput(format!(
                "unknown sort column `{}` for {schema}.{table}",
                spec.column
            )));
        }
    }
    let order_parts = order_by_parts(MYSQL_DIALECT, &req.sort, primary_key)?;
    if !order_parts.is_empty() {
        let _ = write!(sql, " ORDER BY {}", order_parts.join(", "));
    }

    let fetch_limit = u64::from(limit) + 1;
    sql.push_str(" LIMIT ? OFFSET ?");
    params.push(Value::UInt(fetch_limit));
    params.push(Value::UInt(req.offset));
    Ok((sql, params))
}

fn danger_label(kind: DangerKind) -> &'static str {
    match kind {
        DangerKind::Drop => "DROP",
        DangerKind::Truncate => "TRUNCATE",
        DangerKind::DeleteWithoutWhere => "DELETE without WHERE",
        DangerKind::UpdateWithoutWhere => "UPDATE without WHERE",
    }
}

/// Whether `statement` has a CTE or a derived table. The server reports the
/// alias of either as `org_table`, so it could pass for a real table.
fn may_alias_derived_table(statement: &str) -> bool {
    // A server may skip a version comment and see a different statement.
    if has_executable_marker(statement) {
        return true;
    }
    let tokens = tokenize_with(statement, MYSQL_DIALECT);
    if tokens.first().is_some_and(|t| t.is_word("WITH")) {
        return true;
    }
    tokens.windows(3).any(|w| {
        let [previous, open, next] = w else {
            return false;
        };
        let introduces_source = ["FROM", "JOIN", "STRAIGHT_JOIN", "LATERAL"]
            .iter()
            .any(|word| previous.is_word(word))
            || previous.is_punct(',')
            || previous.is_punct('(');
        let starts_query = next.is_punct('(')
            || (next.kind == TokenKind::Word
                && matches!(next.text.as_str(), "SELECT" | "WITH" | "VALUES" | "TABLE"));
        introduces_source && open.is_punct('(') && starts_query
    })
}

/// Replace every source the catalog does not know by `None` (a view can make
/// the server combine its own database with a base table name).
async fn verify_sources(
    conn: &mut Conn,
    sources: Vec<Option<ColumnSource>>,
) -> Result<Vec<Option<ColumnSource>>, MyError> {
    let mut seen = HashSet::new();
    let params: Vec<Value> = sources
        .iter()
        .flatten()
        .filter(|source| seen.insert(&source.table))
        .flat_map(|source| {
            [&source.table.schema, &source.table.name]
                .map(|text| Value::Bytes(text.clone().into_bytes()))
        })
        .collect();
    if params.is_empty() {
        return Ok(sources);
    }
    let predicate = vec!["(TABLE_SCHEMA = ? AND TABLE_NAME = ?)"; params.len() / 2].join(" OR ");
    let sql = format!(
        "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME FROM information_schema.COLUMNS \
         WHERE {predicate}"
    );
    let known = query_rows(conn, &sql, params).await?;
    Ok(sources
        .into_iter()
        .map(|source| {
            source.filter(|source| {
                known.iter().any(|row| {
                    let [Some(schema), Some(table), Some(column)] = row.as_slice() else {
                        return false;
                    };
                    *schema == source.table.schema
                        && *table == source.table.name
                        && column.eq_ignore_ascii_case(&source.column)
                })
            })
        })
        .collect())
}

/// `ER_CANT_CHANGE_TX_CHARACTERISTICS`: a transaction is in progress.
const ER_CANT_CHANGE_TX_CHARACTERISTICS: u16 = 1568;

struct Bootstrap {
    connection_id: u64,
    is_mariadb: bool,
}

async fn bootstrap(profile: &ConnectionProfile, conn: &mut Conn) -> Result<Bootstrap, MyError> {
    let id_rows = query_rows(conn, "SELECT CONNECTION_ID()", Vec::new()).await?;
    let connection_id = id_rows
        .first()
        .and_then(|row| row.first().cloned().flatten())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(|| u64::from(conn.id()));
    let version_rows = query_rows(conn, "SELECT VERSION()", Vec::new()).await?;
    let raw_version = version_rows
        .first()
        .and_then(|row| row.first().cloned().flatten())
        .unwrap_or_default();
    let is_mariadb = is_mariadb_version(&raw_version);
    conn.query_drop(statement_timeout_sql(
        is_mariadb,
        profile.statement_timeout_ms,
    ))
    .await?;
    conn.query_drop(access_mode_sql(profile.access_mode()))
        .await?;
    Ok(Bootstrap {
        connection_id,
        is_mariadb,
    })
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// One live MySQL/MariaDB session.
pub struct MySqlSession {
    conn: tokio::sync::Mutex<Option<Conn>>,
    connection_id: u64,
    is_mariadb: bool,
    read_only: AtomicBool,
    closed: AtomicBool,
    cancel_requested: AtomicBool,
    statement_timeout_ms: AtomicU64,
    /// Settings used to open short-lived connections (KILL QUERY).
    spec: ConnectSpec,
    tunnel: Option<Arc<SshTunnel>>,
    forwarder: Mutex<Option<Arc<TunnelForwarder>>>,
}

impl MySqlSession {
    async fn start(
        profile: &ConnectionProfile,
        mut conn: Conn,
        tunnel: Option<Arc<SshTunnel>>,
        forwarder: Option<Arc<TunnelForwarder>>,
        spec: ConnectSpec,
    ) -> Result<Arc<dyn DbSession>, DbError> {
        let boot = match bootstrap(profile, &mut conn).await {
            Ok(boot) => boot,
            Err(err) => {
                let _ = conn.disconnect().await;
                drop(forwarder);
                if let Some(tunnel) = &tunnel {
                    let _ = tunnel.close().await;
                }
                return Err(map_connect_error(&err));
            }
        };
        Ok(Arc::new(MySqlSession {
            conn: tokio::sync::Mutex::new(Some(conn)),
            connection_id: boot.connection_id,
            is_mariadb: boot.is_mariadb,
            read_only: AtomicBool::new(profile.access_mode().is_read_only()),
            closed: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            statement_timeout_ms: AtomicU64::new(profile.statement_timeout_ms),
            spec,
            tunnel,
            forwarder: Mutex::new(forwarder),
        }))
    }

    fn ensure_open(&self) -> Result<(), DbError> {
        if self.closed.load(Ordering::SeqCst) {
            Err(DbError::Connection("session closed".into()))
        } else {
            Ok(())
        }
    }

    fn begin_operation(&self) -> Result<Instant, DbError> {
        self.ensure_open()?;
        self.cancel_requested.store(false, Ordering::SeqCst);
        Ok(Instant::now())
    }

    fn map_error(&self, err: &MyError) -> DbError {
        map_mysql_error(err, Some(&self.cancel_requested))
    }

    /// Apply the read-only / confirmation guardrails shared by `execute_query`
    /// and `export_query`.
    fn guard_user_sql(
        &self,
        sql: &str,
        export: bool,
        confirmed_dangerous: bool,
    ) -> Result<(), DbError> {
        if self.access_mode().is_read_only() {
            sql_guard::check_read_only_with(sql, MYSQL_DIALECT)?;
            return Ok(());
        }
        let dangers = sql_guard::detect_dangers_with(sql, MYSQL_DIALECT);
        let Some(first) = dangers.first() else {
            return Ok(());
        };
        if export {
            // Exports are meant for reads; there is no confirmation flag here.
            return Err(DbError::InvalidInput(format!(
                "export only runs read statements; statement {} would be dangerous ({})",
                first.statement_index,
                danger_label(first.kind)
            )));
        }
        if confirmed_dangerous {
            return Ok(());
        }
        Err(DbError::ConfirmationRequired { dangers })
    }

    fn take_forwarder(&self) -> Option<Arc<TunnelForwarder>> {
        match self.forwarder.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    /// Open a short-lived second connection and send `KILL QUERY <id>`.
    async fn kill_query(&self) -> Result<(), DbError> {
        let mut conn = connect_spec(&self.spec).await?;
        let sql = format!("KILL QUERY {}", self.connection_id);
        let outcome = conn
            .query_drop(sql)
            .await
            .map_err(|err| map_mysql_error(&err, None));
        let _ = conn.disconnect().await;
        outcome
    }

    async fn execute_statement(
        conn: &mut Conn,
        sql: &str,
        statement_index: usize,
        leading: &[String],
        max_rows: usize,
        max_cell_chars: usize,
    ) -> Result<StatementResult, MyError> {
        let mut query = conn.query_iter(sql).await?;
        let mut first: Option<StatementResult> = None;
        loop {
            let Some(mut stream) = query.stream::<Row>().await? else {
                break;
            };
            let columns = stream.columns();
            let column_count = columns.len();
            let mut batch = RowBatch::new(max_rows, max_cell_chars);
            while let Some(row) = stream.next().await {
                let row = row?;
                if column_count > 0 {
                    let cells = (0..column_count).map(|idx| {
                        let column = &columns[idx];
                        types::cell_value(
                            column.column_type(),
                            column.flags(),
                            column.character_set(),
                            column.column_length(),
                            column.decimals(),
                            row.as_ref(idx),
                        )
                    });
                    batch.push_row(cells);
                }
            }
            if column_count == 0 {
                // OK packet: `affected_rows` was captured before the stream
                // started; keep the value while the stream is still alive.
                let affected = stream.affected_rows();
                drop(stream);
                if first.is_none() {
                    let first_word = leading.first().map(String::as_str).unwrap_or("");
                    first = Some(StatementResult::Command {
                        statement_index,
                        tag: command_tag(leading, affected),
                        rows_affected: rows_affected_for(first_word, affected),
                    });
                }
            } else {
                drop(stream);
                if first.is_none() {
                    let result_columns = columns
                        .iter()
                        .map(|column| ResultColumn {
                            name: column.name_str().into_owned(),
                            type_name: Some(types::column_type_name(
                                column.column_type(),
                                column.flags(),
                                column.character_set(),
                            )),
                        })
                        .collect();
                    first = Some(StatementResult::Rows {
                        statement_index,
                        result: batch.finish(result_columns),
                    });
                }
            }
        }
        Ok(first.unwrap_or_else(|| StatementResult::Command {
            statement_index,
            tag: command_tag(leading, 0),
            rows_affected: None,
        }))
    }
}

#[async_trait]
impl DbSession for MySqlSession {
    fn kind(&self) -> DbKind {
        DbKind::MySql
    }

    fn access_mode(&self) -> AccessMode {
        if self.read_only.load(Ordering::SeqCst) {
            AccessMode::ReadOnly
        } else {
            AccessMode::ReadWrite
        }
    }

    async fn set_access_mode(&self, mode: AccessMode) -> Result<(), DbError> {
        self.ensure_open()?;
        if self.access_mode() == mode {
            return Ok(());
        }
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        conn.query_drop(access_mode_sql(mode))
            .await
            .map_err(|err| self.map_error(&err))?;
        self.read_only.store(mode.is_read_only(), Ordering::SeqCst);
        Ok(())
    }

    async fn server_info(&self) -> Result<ServerInfo, DbError> {
        self.ensure_open()?;
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        let rows = query_rows(
            conn,
            "SELECT VERSION(), DATABASE(), CURRENT_USER()",
            Vec::new(),
        )
        .await
        .map_err(|err| self.map_error(&err))?;
        let row = rows.first();
        let raw_version = row
            .and_then(|row| row.first().cloned().flatten())
            .unwrap_or_default();
        let database = row
            .and_then(|row| row.get(1).cloned().flatten())
            .unwrap_or_default();
        let user = row
            .and_then(|row| row.get(2).cloned().flatten())
            .unwrap_or_default();
        Ok(ServerInfo {
            kind: DbKind::MySql,
            version: server_version_text(&raw_version),
            database,
            user,
            access_mode: self.access_mode(),
        })
    }

    async fn ping(&self) -> Result<Duration, DbError> {
        self.ensure_open()?;
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        let started = Instant::now();
        conn.query_drop("SELECT 1")
            .await
            .map_err(|err| self.map_error(&err))?;
        Ok(started.elapsed())
    }

    async fn list_schemas(&self, include_system: bool) -> Result<Vec<SchemaInfo>, DbError> {
        self.ensure_open()?;
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        introspect::list_schemas(conn, include_system)
            .await
            .map_err(|err| self.map_error(&err))
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        self.ensure_open()?;
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        introspect::list_tables(conn, schema)
            .await
            .map_err(|err| self.map_error(&err))
    }

    async fn get_table_schema(&self, table: &TableRef) -> Result<TableSchema, DbError> {
        self.ensure_open()?;
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        introspect::get_table_schema(conn, &table.schema, &table.name)
            .await
            .map_err(|err| self.map_error(&err))?
            .ok_or_else(|| DbError::NotFound(format!("{}.{}", table.schema, table.name)))
    }

    async fn get_rows(&self, req: &RowsRequest, limits: &QueryLimits) -> Result<RowsPage, DbError> {
        let started = self.begin_operation()?;
        let qualified = format!("{}.{}", req.table.schema, req.table.name);
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;

        let Some(_info) = introspect::find_table(conn, &req.table.schema, &req.table.name)
            .await
            .map_err(|err| self.map_error(&err))?
        else {
            return Err(DbError::NotFound(qualified));
        };
        let primary_key = introspect::fetch_primary_key(conn, &req.table.schema, &req.table.name)
            .await
            .map_err(|err| self.map_error(&err))?;
        let mut columns = introspect::fetch_columns(conn, &req.table.schema, &req.table.name)
            .await
            .map_err(|err| self.map_error(&err))?;
        for column in &mut columns {
            column.is_primary_key = primary_key.contains(&column.name);
        }

        let max_limit = limits.effective_max_rows().min(u32::MAX as usize) as u32;
        let limit = req.limit.clamp(1, max_limit);
        let offset = req.offset;

        let result_columns: Vec<ResultColumn> = columns
            .iter()
            .map(|column| ResultColumn {
                name: column.name.clone(),
                type_name: Some(column.data_type.clone()),
            })
            .collect();

        if columns.is_empty() {
            return Ok(RowsPage {
                result: ResultSet {
                    columns: result_columns,
                    rows: Vec::new(),
                    truncated_cells: Vec::new(),
                    row_count: 0,
                    has_more: false,
                },
                offset,
                limit,
                elapsed_ms: elapsed_ms(started),
            });
        }

        let column_names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
        let (sql, params) = build_rows_sql(
            &req.table.schema,
            &req.table.name,
            &column_names,
            &primary_key,
            req,
            limit,
        )?;
        let max_chars = limits.effective_max_cell_chars();

        let mut query = conn
            .exec_iter(sql.as_str(), Params::Positional(params))
            .await
            .map_err(|err| self.map_error(&err))?;
        let mut batch = RowBatch::new(limit as usize, max_chars);
        if let Some(mut stream) = query
            .stream::<Row>()
            .await
            .map_err(|err| self.map_error(&err))?
        {
            let meta_columns = stream.columns();
            while let Some(row) = stream.next().await {
                let row = row.map_err(|err| self.map_error(&err))?;
                let cells = (0..meta_columns.len()).map(|idx| {
                    let column = &meta_columns[idx];
                    types::cell_value(
                        column.column_type(),
                        column.flags(),
                        column.character_set(),
                        column.column_length(),
                        column.decimals(),
                        row.as_ref(idx),
                    )
                });
                batch.push_row(cells);
            }
            drop(stream);
        }
        let _ = query.drop_result().await;

        let result = batch.finish(result_columns);
        let elapsed = elapsed_ms(started);
        tracing::debug!(elapsed_ms = elapsed, rows = result.row_count, "get_rows");
        Ok(RowsPage {
            result,
            offset,
            limit,
            elapsed_ms: elapsed,
        })
    }

    async fn execute_query(
        &self,
        req: &QueryRequest,
        limits: &QueryLimits,
    ) -> Result<QueryOutcome, DbError> {
        let started = self.begin_operation()?;
        self.guard_user_sql(&req.sql, false, req.confirmed_dangerous)?;

        let spans = sql_guard::split_statements_with(&req.sql, MYSQL_DIALECT);
        if spans.is_empty() {
            return Ok(QueryOutcome {
                results: Vec::new(),
                elapsed_ms: elapsed_ms(started),
            });
        }

        let max_rows = limits.clamp_requested_rows(req.max_rows);
        let max_cell_chars = limits.effective_max_cell_chars();

        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        let mut results = Vec::with_capacity(spans.len());
        for (index, span) in spans.iter().enumerate() {
            let text = span.as_str(&req.sql);
            let leading = sql_guard::leading_words_with(text, MYSQL_DIALECT);
            let result = MySqlSession::execute_statement(
                conn,
                text,
                index,
                &leading,
                max_rows,
                max_cell_chars,
            )
            .await
            .map_err(|err| self.map_error(&err))?;
            results.push(result);
        }

        let elapsed = elapsed_ms(started);
        tracing::debug!(
            elapsed_ms = elapsed,
            statements = results.len(),
            "execute_query"
        );
        Ok(QueryOutcome {
            results,
            elapsed_ms: elapsed,
        })
    }

    async fn column_sources(&self, sql: &str) -> Result<Vec<Option<ColumnSource>>, DbError> {
        let statement = single_read_statement(sql, MYSQL_DIALECT)?;
        self.ensure_open()?;
        if may_alias_derived_table(statement) {
            return Ok(Vec::new());
        }
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        // Errors are mapped without the cancel flag, which belongs to the
        // running query.
        let map = |err: MyError| map_mysql_error(&err, None);
        let prepared = conn.prep(statement).await.map_err(map)?;
        let sources = prepared
            .columns()
            .iter()
            .map(|column| {
                let schema = column.schema_str();
                let table = column.org_table_str();
                let name = column.org_name_str();
                (!schema.is_empty() && !table.is_empty() && !name.is_empty()).then(|| {
                    ColumnSource {
                        table: TableRef {
                            schema: schema.into_owned(),
                            name: table.into_owned(),
                        },
                        column: name.into_owned(),
                    }
                })
            })
            .collect();
        conn.close(prepared).await.map_err(map)?;
        verify_sources(conn, sources).await.map_err(map)
    }

    async fn execute_read(
        &self,
        sql: &str,
        max_rows: Option<usize>,
        limits: &QueryLimits,
    ) -> Result<QueryOutcome, DbError> {
        let statement = single_read_statement(sql, MYSQL_DIALECT)?;
        let started = self.begin_operation()?;
        // Held throughout, so nothing runs between the one-shot and the select.
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        let open_transaction = || DbError::InvalidInput(OPEN_TRANSACTION_MESSAGE.into());

        let autocommit = query_rows(conn, "SELECT @@session.autocommit", Vec::new())
            .await
            .map_err(|err| self.map_error(&err))?;
        if autocommit.first().and_then(|row| row.first()?.as_deref()) != Some("1") {
            return Err(open_transaction());
        }
        // The server refuses to prepare more than one statement, which backs up
        // the lexical check before the text protocol runs it.
        let prepared = conn
            .prep(statement)
            .await
            .map_err(|err| self.map_error(&err))?;
        conn.close(prepared)
            .await
            .map_err(|err| self.map_error(&err))?;
        conn.query_drop("SET TRANSACTION READ ONLY")
            .await
            .map_err(|err| match &err {
                MyError::Server(server) if server.code == ER_CANT_CHANGE_TX_CHARACTERISTICS => {
                    open_transaction()
                }
                _ => self.map_error(&err),
            })?;

        let leading = sql_guard::leading_words_with(statement, MYSQL_DIALECT);
        let outcome = MySqlSession::execute_statement(
            conn,
            statement,
            0,
            &leading,
            limits.clamp_requested_rows(max_rows),
            limits.effective_max_cell_chars(),
        )
        .await
        .map_err(|err| self.map_error(&err));

        // A statement that used no transaction leaves the one-shot pending.
        // Retried once because a late KILL QUERY may hit the first attempt.
        let restored = if self.access_mode().is_read_only() {
            Ok(())
        } else {
            const RESTORE: &str = "SET TRANSACTION READ WRITE";
            match conn.query_drop(RESTORE).await {
                Ok(()) => Ok(()),
                Err(_) => conn.query_drop(RESTORE).await,
            }
        };
        let result = outcome?;
        restored.map_err(|err| self.map_error(&err))?;

        let elapsed = elapsed_ms(started);
        tracing::debug!(elapsed_ms = elapsed, "execute_read");
        Ok(QueryOutcome {
            results: vec![result],
            elapsed_ms: elapsed,
        })
    }

    async fn execute_script(&self, sql: &str) -> Result<(), DbError> {
        self.begin_operation()?;
        if self.access_mode().is_read_only() {
            return Err(DbError::ReadOnlyViolation {
                statement_index: 0,
                reason: "scripts require a read-write session".into(),
            });
        }
        let spans = sql_guard::split_statements_with(sql, MYSQL_DIALECT);
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        for span in &spans {
            conn.query_drop(span.as_str(sql))
                .await
                .map_err(|err| self.map_error(&err))?;
        }
        Ok(())
    }

    async fn export_query(
        &self,
        sql: &str,
        format: ExportFormat,
        sink: &mut (dyn Write + Send),
    ) -> Result<u64, DbError> {
        self.begin_operation()?;
        self.guard_user_sql(sql, true, false)?;

        let spans = sql_guard::split_statements_with(sql, MYSQL_DIALECT);
        let mut writer = ExportWriter::new(format, sink);
        if spans.is_empty() {
            writer.finish()?;
            return Ok(0);
        }

        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;

        let mut rows_written: u64 = 0;
        let mut export_finished = false;
        for span in &spans {
            let mut query = conn
                .query_iter(span.as_str(sql))
                .await
                .map_err(|err| self.map_error(&err))?;
            loop {
                let Some(mut stream) = query
                    .stream::<Row>()
                    .await
                    .map_err(|err| self.map_error(&err))?
                else {
                    break;
                };
                let columns = stream.columns();
                let column_count = columns.len();
                if column_count == 0 {
                    while let Some(row) = stream.next().await {
                        row.map_err(|err| self.map_error(&err))?;
                    }
                    drop(stream);
                    continue;
                }
                let names: Vec<String> = columns
                    .iter()
                    .map(|column| column.name_str().into_owned())
                    .collect();
                let mut exporting = false;
                while let Some(row) = stream.next().await {
                    let row = row.map_err(|err| self.map_error(&err))?;
                    if export_finished {
                        continue;
                    }
                    if !exporting {
                        writer.begin(&names)?;
                        exporting = true;
                    }
                    let cells: Vec<Option<String>> = (0..column_count)
                        .map(|idx| {
                            let column = &columns[idx];
                            types::cell_value(
                                column.column_type(),
                                column.flags(),
                                column.character_set(),
                                column.column_length(),
                                column.decimals(),
                                row.as_ref(idx),
                            )
                        })
                        .collect();
                    let refs: Vec<Option<&str>> =
                        cells.iter().map(|cell| cell.as_deref()).collect();
                    writer.write_row(&refs)?;
                    rows_written += 1;
                }
                drop(stream);
                if exporting {
                    export_finished = true;
                }
            }
        }

        writer.finish()?;
        tracing::debug!(rows = rows_written, "export_query");
        Ok(rows_written)
    }

    async fn set_statement_timeout(&self, ms: u64) -> Result<(), DbError> {
        self.ensure_open()?;
        let sql = statement_timeout_sql(self.is_mariadb, ms);
        let mut guard = self.conn.lock().await;
        let conn = guard
            .as_mut()
            .ok_or_else(|| DbError::Connection("session closed".into()))?;
        conn.query_drop(sql)
            .await
            .map_err(|err| self.map_error(&err))?;
        self.statement_timeout_ms.store(ms, Ordering::SeqCst);
        Ok(())
    }

    async fn cancel_query(&self) -> Result<(), DbError> {
        self.ensure_open()?;
        self.cancel_requested.store(true, Ordering::SeqCst);
        match self.kill_query().await {
            Ok(()) => Ok(()),
            Err(err) => {
                self.cancel_requested.store(false, Ordering::SeqCst);
                Err(err)
            }
        }
    }

    async fn disconnect(&self) -> Result<(), DbError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        // Stop accepting new forwarded TCP connections first.
        drop(self.take_forwarder());
        let connection = {
            let mut guard = self.conn.lock().await;
            guard.take()
        };
        if let Some(conn) = connection
            && let Err(err) = conn.disconnect().await
        {
            tracing::debug!(error = %err, "MySQL disconnect failed");
        }
        if let Some(tunnel) = &self.tunnel
            && let Err(err) = tunnel.close().await
        {
            tracing::debug!(
                error_kind = err.kind_str(),
                "failed to close SSH tunnel during disconnect"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SortDirection;
    use mysql_async::ServerError;

    fn spec() -> ConnectSpec {
        ConnectSpec {
            connect_host: "127.0.0.1".into(),
            connect_port: 3307,
            tls_hostname_override: Some("db.example".into()),
            username: "user".into(),
            password: Some(SecretString::from("s3cr3t".to_string())),
            database: "test".into(),
            ssl: ssl_settings_for(&SslConfig::default()),
            timeout_ms: 5000,
        }
    }

    #[test]
    fn derived_tables_and_ctes_are_detected() {
        for sql in [
            "WITH c AS (SELECT 1) SELECT * FROM c",
            "SELECT * FROM (SELECT id FROM t) AS u",
            "SELECT * FROM a JOIN (SELECT 1) b",
            "SELECT * FROM a STRAIGHT_JOIN (SELECT 1) b",
            "SELECT * FROM a, LATERAL (SELECT 1) b",
            "SELECT * FROM a, (VALUES ROW(1)) b",
            "SELECT * FROM ((SELECT 1)) b",
            "SELECT * FROM (TABLE t) b",
        ] {
            assert!(may_alias_derived_table(sql), "{sql}");
        }
        for sql in [
            "SELECT id FROM t",
            "SELECT count(*) FROM (a JOIN b USING (id))",
            "SELECT id FROM t WHERE id IN (SELECT id FROM u)",
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM u)",
            "SELECT '(SELECT' FROM t",
        ] {
            assert!(!may_alias_derived_table(sql), "{sql}");
        }
    }

    // Older servers skip the comment and see a derived table.
    #[test]
    fn derived_table_behind_skipped_comment_is_detected() {
        let sql = "SELECT a FROM /*!99999 x */ (SELECT 1 AS a) d";
        assert!(may_alias_derived_table(sql), "{sql}");
    }

    #[test]
    fn ssl_settings_map_each_mode() {
        let disable = ssl_settings_for(&SslConfig {
            mode: SslMode::Disable,
            root_cert_path: None,
        });
        assert!(!disable.use_tls);
        assert!(!disable.allow_plain_fallback);

        let prefer = ssl_settings_for(&SslConfig {
            mode: SslMode::Prefer,
            root_cert_path: None,
        });
        assert!(prefer.use_tls);
        assert!(prefer.allow_plain_fallback);
        assert!(prefer.accept_invalid_certs);
        assert!(prefer.skip_domain_validation);

        let require = ssl_settings_for(&SslConfig {
            mode: SslMode::Require,
            root_cert_path: None,
        });
        assert!(require.use_tls);
        assert!(!require.allow_plain_fallback);
        assert!(require.accept_invalid_certs);
        assert!(require.skip_domain_validation);

        let verify_ca = ssl_settings_for(&SslConfig {
            mode: SslMode::VerifyCa,
            root_cert_path: None,
        });
        assert!(verify_ca.use_tls);
        assert!(!verify_ca.allow_plain_fallback);
        assert!(!verify_ca.accept_invalid_certs);
        assert!(verify_ca.skip_domain_validation);
        assert!(!verify_ca.disable_builtin_roots);

        let root = PathBuf::from("C:/certs/ca.pem");
        let verify_full = ssl_settings_for(&SslConfig {
            mode: SslMode::VerifyFull,
            root_cert_path: Some(root.clone()),
        });
        assert!(verify_full.use_tls);
        assert!(!verify_full.accept_invalid_certs);
        assert!(!verify_full.skip_domain_validation);
        assert_eq!(verify_full.root_cert_path, Some(root));
        assert!(verify_full.disable_builtin_roots);
    }

    #[test]
    fn build_opts_uses_profile_fields_without_a_url() {
        let opts = build_opts(&spec(), true);
        assert_eq!(opts.ip_or_hostname(), "127.0.0.1");
        assert_eq!(opts.tcp_port(), 3307);
        assert_eq!(opts.user(), Some("user"));
        assert_eq!(opts.pass(), Some("s3cr3t"));
        assert_eq!(opts.db_name(), Some("test"));
        assert_eq!(opts.init(), &["SET NAMES utf8mb4".to_string()]);
        let ssl = opts.ssl_opts().expect("TLS enabled");
        assert!(ssl.accept_invalid_certs());
        assert!(ssl.skip_domain_validation());
        assert_eq!(ssl.tls_hostname_override(), Some("db.example"));

        let plain = build_opts(&spec(), false);
        assert!(plain.ssl_opts().is_none());

        let mut empty = spec();
        empty.database = String::new();
        let opts = build_opts(&empty, true);
        assert_eq!(opts.db_name(), None);
    }

    #[test]
    fn server_flavour_and_statement_timeout_sql() {
        assert!(is_mariadb_version(
            "10.11.6-MariaDB-1:10.11.6+maria~ubu2204"
        ));
        assert!(is_mariadb_version("5.5.5-10.11.6-MariaDB"));
        assert!(!is_mariadb_version("8.0.36"));
        assert!(server_version_text("10.11.6-MariaDB").contains("MariaDB"));
        assert!(server_version_text("10.11.6-mariadb").contains("MariaDB"));
        assert_eq!(server_version_text("8.0.36"), "8.0.36");

        assert_eq!(
            statement_timeout_sql(false, 250),
            "SET SESSION max_execution_time = 250"
        );
        assert_eq!(
            statement_timeout_sql(false, 0),
            "SET SESSION max_execution_time = 0"
        );
        assert_eq!(
            statement_timeout_sql(true, 250),
            "SET SESSION max_statement_time = 0.25"
        );
        assert_eq!(
            statement_timeout_sql(true, 1),
            "SET SESSION max_statement_time = 0.001"
        );
        assert_eq!(
            statement_timeout_sql(true, 1500),
            "SET SESSION max_statement_time = 1.5"
        );
        assert_eq!(
            statement_timeout_sql(true, 0),
            "SET SESSION max_statement_time = 0"
        );
    }

    #[test]
    fn access_mode_and_init_sql() {
        assert_eq!(
            access_mode_sql(AccessMode::ReadOnly),
            "SET SESSION TRANSACTION READ ONLY"
        );
        assert_eq!(
            access_mode_sql(AccessMode::ReadWrite),
            "SET SESSION TRANSACTION READ WRITE"
        );
    }

    #[test]
    fn build_rows_sql_quotes_identifiers_and_binds_values() {
        let mut req = RowsRequest {
            table: TableRef {
                schema: "my`db".into(),
                name: "order items".into(),
            },
            offset: 20,
            limit: 10,
            sort: vec![crate::model::SortSpec {
                column: "note".into(),
                direction: SortDirection::Desc,
            }],
            quick_filter: Some("a_b%".into()),
        };
        let columns = vec!["id".to_string(), "note".to_string()];
        let pk = vec!["id".to_string()];
        let (sql, params) =
            build_rows_sql(&req.table.schema, &req.table.name, &columns, &pk, &req, 10)
                .expect("sql");
        assert_eq!(
            sql,
            "SELECT t.`id`, t.`note` FROM `my``db`.`order items` AS t \
             WHERE LOWER(CONCAT_WS(' ', t.`id`, t.`note`)) LIKE LOWER(?) ESCAPE '\\\\' \
             ORDER BY (t.`note` IS NULL), t.`note` DESC LIMIT ? OFFSET ?"
        );
        assert_eq!(params.len(), 3);
        assert_eq!(params[0], Value::Bytes(b"%a\\_b\\%%".to_vec()));
        assert_eq!(params[1], Value::UInt(11));
        assert_eq!(params[2], Value::UInt(20));

        // Several sort columns keep their priority order.
        req.sort.push(crate::model::SortSpec {
            column: "id".into(),
            direction: SortDirection::Asc,
        });
        let (sql, _) = build_rows_sql(&req.table.schema, &req.table.name, &columns, &pk, &req, 10)
            .expect("sql");
        assert!(sql.contains(
            " ORDER BY (t.`note` IS NULL), t.`note` DESC, (t.`id` IS NULL), t.`id` ASC LIMIT"
        ));

        // Default ordering uses the primary key ascending.
        req.sort.clear();
        req.quick_filter = None;
        req.offset = 0;
        let (sql, params) =
            build_rows_sql(&req.table.schema, &req.table.name, &columns, &pk, &req, 10)
                .expect("sql");
        assert!(sql.contains(" ORDER BY t.`id` ASC LIMIT ? OFFSET ?"));
        assert!(!sql.contains("WHERE"));
        assert_eq!(params, vec![Value::UInt(11), Value::UInt(0)]);

        // Unknown sort column is rejected.
        req.sort = vec![crate::model::SortSpec {
            column: "missing".into(),
            direction: SortDirection::Asc,
        }];
        assert!(matches!(
            build_rows_sql(&req.table.schema, &req.table.name, &columns, &pk, &req, 10),
            Err(DbError::InvalidInput(_))
        ));
    }

    #[test]
    fn command_tags_and_rows_affected() {
        let leading = |sql: &str| sql_guard::leading_words_with(sql, MYSQL_DIALECT);
        assert_eq!(
            command_tag(&leading("INSERT INTO t VALUES (1)"), 5),
            "INSERT 0 5"
        );
        assert_eq!(command_tag(&leading("UPDATE t SET a=1"), 3), "UPDATE 3");
        assert_eq!(command_tag(&leading("DELETE FROM t"), 2), "DELETE 2");
        assert_eq!(
            command_tag(&leading("REPLACE INTO t VALUES (1)"), 1),
            "REPLACE 1"
        );
        assert_eq!(
            command_tag(&leading("CREATE TABLE x (id int)"), 0),
            "CREATE TABLE"
        );
        assert_eq!(command_tag(&leading("DROP TABLE x"), 0), "DROP TABLE");
        assert_eq!(command_tag(&leading("BEGIN"), 0), "BEGIN");
        assert_eq!(command_tag(&leading("SET autocommit = 0"), 0), "SET");
        assert_eq!(command_tag(&[], 0), "OK");

        assert_eq!(rows_affected_for("INSERT", 5), Some(5));
        assert_eq!(rows_affected_for("UPDATE", 3), Some(3));
        assert_eq!(rows_affected_for("DELETE", 2), Some(2));
        assert_eq!(rows_affected_for("REPLACE", 1), Some(1));
        assert_eq!(rows_affected_for("CREATE", 0), None);
        assert_eq!(rows_affected_for("SET", 0), None);
    }

    #[test]
    fn truncation_index_is_char_boundary_safe() {
        assert_eq!(truncation_index("abc", 3), None);
        assert_eq!(truncation_index("abcd", 3), Some(3));
        assert_eq!(truncation_index("äöü😀x", 3), Some("äöü".len()));
        assert_eq!(truncation_index("", 0), None);
        assert_eq!(truncation_index("a", 0), Some(0));
    }

    #[test]
    fn row_batch_truncates_cells_and_caps_rows() {
        let mut batch = RowBatch::new(1, 4);
        batch.push_row(vec![
            Some("abcdef".to_string()),
            None,
            Some("äöü😀x".to_string()),
        ]);
        batch.push_row(vec![Some("second".to_string())]);
        let result = batch.finish(vec![ResultColumn {
            name: "c".into(),
            type_name: None,
        }]);
        assert_eq!(result.row_count, 1);
        assert!(result.has_more);
        assert_eq!(
            result.rows,
            vec![vec![
                Some("abcd".to_string()),
                None,
                Some("äöü😀".to_string())
            ]]
        );
        assert_eq!(result.truncated_cells, vec![[0, 0], [0, 2]]);
    }

    #[test]
    fn error_mapping_covers_cancel_timeout_auth_and_server_errors() {
        let flag = AtomicBool::new(true);
        let cancelled = MyError::Server(ServerError {
            code: 1317,
            message: "Query execution was interrupted".into(),
            state: "70100".into(),
        });
        assert_eq!(map_mysql_error(&cancelled, Some(&flag)), DbError::Cancelled);
        assert!(!flag.load(Ordering::SeqCst));

        let timeout = MyError::Server(ServerError {
            code: 3024,
            message: "Query execution was interrupted, maximum statement execution time exceeded"
                .into(),
            state: "HY000".into(),
        });
        assert_eq!(map_mysql_error(&timeout, Some(&flag)), DbError::Timeout);

        let mariadb_timeout = MyError::Server(ServerError {
            code: 1969,
            message: "Statement canceled due to max_statement_time exceeded".into(),
            state: "70100".into(),
        });
        assert_eq!(map_mysql_error(&mariadb_timeout, None), DbError::Timeout);

        let auth = MyError::Server(ServerError {
            code: 1045,
            message: "Access denied for user 'root'@'localhost' (using password: YES)".into(),
            state: "28000".into(),
        });
        match map_mysql_error(&auth, None) {
            DbError::Connection(message) => {
                assert!(message.contains("authentication failed"));
                assert!(message.contains("1045"));
                assert!(!message.contains("s3cr3t"));
            }
            other => panic!("expected Connection, got {other:?}"),
        }

        let server = MyError::Server(ServerError {
            code: 1146,
            message: "Table 'test.missing' doesn't exist".into(),
            state: "42S02".into(),
        });
        match map_mysql_error(&server, None) {
            DbError::Database { message, code, .. } => {
                assert!(message.contains("Table 'test.missing' doesn't exist"));
                assert!(message.contains("1146"));
                assert!(message.contains("42S02"));
                assert_eq!(code.as_deref(), Some("42S02"));
            }
            other => panic!("expected Database, got {other:?}"),
        }

        let no_ssl = MyError::Driver(DriverError::NoClientSslFlagFromServer);
        assert!(matches!(map_mysql_error(&no_ssl, None), DbError::Tls(_)));
        let closed = MyError::Driver(DriverError::ConnectionClosed);
        assert!(matches!(
            map_mysql_error(&closed, None),
            DbError::Connection(message) if message == "connection closed"
        ));
    }
}
