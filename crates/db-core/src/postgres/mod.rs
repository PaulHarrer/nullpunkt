//! PostgreSQL driver built on `tokio-postgres` with `rustls` TLS.
//!
//! # Security layers
//!
//! 1. **Database-enforced read-only**: read-only sessions are initialised with
//!    `SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY` and
//!    `SET default_transaction_read_only = on`. This also stops writes hidden
//!    inside functions (`SELECT writing_fn()`) with SQLSTATE `25006`.
//! 2. **SQL guard before every user query** (`execute_query`, `export_query`):
//!    in read-only mode [`sql_guard::check_read_only`] rejects everything that
//!    is not a pure read — including `SET`, `BEGIN READ WRITE`, `COMMIT`,
//!    `SELECT ... INTO` and data-modifying CTEs. In read-write mode
//!    [`sql_guard::detect_dangers`] requires `confirmed_dangerous` for
//!    `DROP`, `TRUNCATE`, and `DELETE`/`UPDATE` without `WHERE`.
//! 3. **Secrets**: the password is taken from a [`secrecy::SecretString`],
//!    placed into a programmatically built `tokio_postgres::Config` (never a
//!    URL), and never logged. Errors and `Debug` output contain no credentials.

mod introspect;
mod tls;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::future::Future;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinHandle;
use tokio_postgres::error::{DbError as PgDbError, ErrorPosition};
use tokio_postgres::tls::{MakeTlsConnect, NoTls, TlsConnect};
use tokio_postgres::types::ToSql;
use tokio_postgres::{CancelToken, Client, Config as PgConfig, SimpleQueryMessage};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::config::{AccessMode, ConnectionProfile, QueryLimits};
use crate::dialect::SqlDialect;
use crate::driver::{
    ConnectCredentials, DatabaseDriver, DbSession, OPEN_TRANSACTION_MESSAGE, single_read_statement,
};
use crate::error::DbError;
use crate::export::{ExportFormat, ExportWriter};
use crate::ident::quote_ident;
use crate::kind::DbKind;
use crate::model::{
    ColumnSource, QueryOutcome, QueryRequest, ResultColumn, ResultSet, RowsPage, RowsRequest,
    SchemaInfo, ServerInfo, StatementResult, TableInfo, TableRef, TableSchema,
};
use crate::rows_sql::{filter_pattern, filter_predicate, order_by_parts};
use crate::sql_guard::{self, DangerKind};
use crate::ssh::{KnownHostsStore, SshTunnel};
use tls::Verification;

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

/// Join an error's `Display` plus its `source()` chain (deduplicating identical
/// adjacent messages). Nothing in these messages contains credentials because
/// the connection is configured programmatically and errors never echo config.
fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(source) = current {
        let text = source.to_string();
        if parts.last().map(String::as_str) != Some(text.as_str()) {
            parts.push(text);
        }
        current = source.source();
    }
    parts.join(": ")
}

fn chain_has_rustls_error(err: &tokio_postgres::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(source) = current {
        if source.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        current = source.source();
    }
    false
}

fn map_transport_error(err: &tokio_postgres::Error) -> DbError {
    if err.is_closed() {
        return DbError::Connection("connection closed".into());
    }
    let message = error_chain(err);
    if chain_has_rustls_error(err) || message.to_ascii_lowercase().contains("tls") {
        DbError::Tls(message)
    } else {
        DbError::Connection(message)
    }
}

fn database_error_fields(db: &PgDbError) -> DbError {
    let position = match db.position() {
        Some(ErrorPosition::Original(pos)) => Some(*pos),
        _ => None,
    };
    DbError::Database {
        message: db.message().to_string(),
        code: Some(db.code().code().to_string()),
        detail: db.detail().map(str::to_string),
        hint: db.hint().map(str::to_string),
        position,
    }
}

/// Map a `tokio-postgres` error onto [`DbError`].
///
/// SQLSTATE `57014` (query_canceled) is reported as [`DbError::Cancelled`] when
/// we requested the cancel, otherwise as [`DbError::Timeout`] (statement_timeout).
fn map_pg_error(err: &tokio_postgres::Error, cancel_requested: Option<&AtomicBool>) -> DbError {
    if let Some(db) = err.as_db_error() {
        if db.code().code() == "57014" {
            let cancelled = cancel_requested.is_some_and(|flag| flag.swap(false, Ordering::SeqCst));
            return if cancelled {
                DbError::Cancelled
            } else {
                DbError::Timeout
            };
        }
        return database_error_fields(db);
    }
    map_transport_error(err)
}

fn map_connect_error(err: &tokio_postgres::Error) -> DbError {
    map_pg_error(err, None)
}

// ---------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------

/// The PostgreSQL [`DatabaseDriver`].
#[derive(Clone, Debug)]
pub struct PgDriver {
    known_hosts: Arc<KnownHostsStore>,
}

impl PgDriver {
    /// Create a driver whose SSH tunnels verify jump-host keys against
    /// `known_hosts` (TOFU).
    pub fn new(known_hosts: Arc<KnownHostsStore>) -> Self {
        Self { known_hosts }
    }
}

#[derive(Clone)]
enum CancelTls {
    None,
    Rustls(MakeRustlsConnect),
}

/// TLS connector configuration shared by the direct and tunnelled paths.
#[derive(Clone)]
enum TlsSetup {
    None,
    Rustls(MakeRustlsConnect),
}

impl TlsSetup {
    fn for_profile(profile: &ConnectionProfile) -> Result<Self, DbError> {
        let plan = tls::plan_for(profile.ssl.mode);
        match plan.verification {
            Verification::None => Ok(Self::None),
            verification => Ok(Self::Rustls(tls::build_connector(
                &profile.ssl,
                verification,
            )?)),
        }
    }

    fn cancel_tls(&self) -> CancelTls {
        match self {
            Self::None => CancelTls::None,
            Self::Rustls(connector) => CancelTls::Rustls(connector.clone()),
        }
    }
}

struct Connected {
    client: Client,
    connection_task: JoinHandle<()>,
    cancel_tls: CancelTls,
    tunnel: Option<Arc<SshTunnel>>,
}

fn connected_with<F, E>(
    client: Client,
    connection: F,
    cancel_tls: CancelTls,
    tunnel: Option<Arc<SshTunnel>>,
) -> Connected
where
    F: Future<Output = Result<(), E>> + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let connection_task = tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::debug!(%error, "postgres connection ended");
        }
    });
    Connected {
        client,
        connection_task,
        cancel_tls,
        tunnel,
    }
}

fn infallible<T>(never: std::convert::Infallible) -> T {
    match never {}
}

/// Build a rustls `TlsConnect` for the concrete stream type `S`, using the
/// profile's database host for certificate/hostname verification (SNI).
fn make_rustls_connect<S>(
    connector: &mut MakeRustlsConnect,
    host: &str,
    _stream: &S,
) -> Result<<MakeRustlsConnect as MakeTlsConnect<S>>::TlsConnect, DbError>
where
    MakeRustlsConnect: MakeTlsConnect<S, Error = std::convert::Infallible>,
{
    connector.make_tls_connect(host).map_err(infallible)
}

async fn connect_raw_pg<S, T>(
    config: &PgConfig,
    stream: S,
    tls: T,
    cancel_tls: CancelTls,
    tunnel: Option<Arc<SshTunnel>>,
) -> Result<Connected, DbError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: TlsConnect<S> + Send + 'static,
    T::Future: Send + 'static,
    T::Stream: Send + 'static,
{
    let (client, connection) = config
        .connect_raw(stream, tls)
        .await
        .map_err(|e| map_connect_error(&e))?;
    Ok(connected_with(client, connection, cancel_tls, tunnel))
}

/// Build a `tokio_postgres::Config` field by field. Never parses a URL, so a
/// password can never end up inside a string that might be logged or echoed.
fn build_pg_config(profile: &ConnectionProfile, password: Option<&SecretString>) -> PgConfig {
    let mut config = PgConfig::new();
    config
        .host(&profile.host)
        .port(profile.port)
        .dbname(&profile.database)
        .user(&profile.username)
        .application_name("Nullpunkt")
        .ssl_mode(tls::plan_for(profile.ssl.mode).pg_mode);
    if profile.connect_timeout_ms > 0 {
        config.connect_timeout(Duration::from_millis(profile.connect_timeout_ms));
    }
    if let Some(secret) = password {
        config.password(secret.expose_secret());
    }
    config
}

async fn connect_pg(
    profile: &ConnectionProfile,
    password: Option<&SecretString>,
    ssh_secret: Option<&SecretString>,
    known_hosts: &KnownHostsStore,
) -> Result<Connected, DbError> {
    let config = build_pg_config(profile, password);
    let tls_setup = TlsSetup::for_profile(profile)?;
    let timeout =
        (profile.connect_timeout_ms > 0).then(|| Duration::from_millis(profile.connect_timeout_ms));

    let tunnel_config = profile.ssh_tunnel.as_ref().filter(|tunnel| tunnel.enabled);

    if let Some(tunnel_config) = tunnel_config {
        let tunnel =
            Arc::new(SshTunnel::connect(tunnel_config, ssh_secret, known_hosts, timeout).await?);
        let connect_future = async {
            let stream = tunnel.open_stream(&profile.host, profile.port).await?;
            match &tls_setup {
                TlsSetup::None => {
                    connect_raw_pg(
                        &config,
                        stream,
                        NoTls,
                        CancelTls::None,
                        Some(Arc::clone(&tunnel)),
                    )
                    .await
                }
                TlsSetup::Rustls(connector) => {
                    let mut connector = connector.clone();
                    let tls = make_rustls_connect(&mut connector, &profile.host, &stream)?;
                    connect_raw_pg(
                        &config,
                        stream,
                        tls,
                        CancelTls::Rustls(connector),
                        Some(Arc::clone(&tunnel)),
                    )
                    .await
                }
            }
        };
        let result = match timeout {
            Some(limit) => match tokio::time::timeout(limit, connect_future).await {
                Ok(result) => result,
                Err(_) => Err(DbError::Connection(format!(
                    "connection timed out after {} ms",
                    limit.as_millis()
                ))),
            },
            None => connect_future.await,
        };
        if result.is_err() {
            let _ = tunnel.close().await;
        }
        return result;
    }

    let cancel_tls = tls_setup.cancel_tls();
    match &tls_setup {
        TlsSetup::None => {
            let (client, connection) = config
                .connect(NoTls)
                .await
                .map_err(|e| map_connect_error(&e))?;
            Ok(connected_with(client, connection, cancel_tls, None))
        }
        TlsSetup::Rustls(connector) => {
            let (client, connection) = config
                .connect(connector.clone())
                .await
                .map_err(|e| map_connect_error(&e))?;
            Ok(connected_with(client, connection, cancel_tls, None))
        }
    }
}

#[async_trait]
impl DatabaseDriver for PgDriver {
    fn kind(&self) -> DbKind {
        DbKind::Postgres
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        credentials: ConnectCredentials<'_>,
    ) -> Result<Arc<dyn DbSession>, DbError> {
        profile.validate()?;
        let connected = connect_pg(
            profile,
            credentials.password,
            credentials.ssh_secret,
            self.known_hosts.as_ref(),
        )
        .await?;
        PgSession::start(profile, connected).await
    }
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

/// One live PostgreSQL session.
pub struct PgSession {
    client: Client,
    cancel_token: CancelToken,
    cancel_tls: CancelTls,
    /// SSH tunnel carrying this session, when one is in use.
    tunnel: Option<Arc<SshTunnel>>,
    /// Database endpoint as seen from the SSH server (used for cancellation).
    cancel_host: String,
    cancel_port: u16,
    /// Current access mode (atomic so it can be changed through `&self`).
    read_only: AtomicBool,
    closed: AtomicBool,
    cancel_requested: AtomicBool,
    connection_task: Mutex<Option<JoinHandle<()>>>,
    statement_timeout_ms: AtomicU64,
}

/// Session-level statements that switch PostgreSQL's default transaction
/// characteristics to read-only (database-enforced write rejection).
const READ_ONLY_SQL: &str =
    "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY; SET default_transaction_read_only = on;";

/// Session-level statements that switch PostgreSQL's default transaction
/// characteristics back to read-write.
const READ_WRITE_SQL: &str = "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; SET default_transaction_read_only = off;";

/// Initialisation batch executed right after connecting.
fn init_sql(profile: &ConnectionProfile) -> String {
    let mut sql = format!(
        "SET statement_timeout = {}; SET standard_conforming_strings = on; SET client_encoding = 'UTF8';",
        profile.statement_timeout_ms
    );
    if profile.read_only {
        sql.push(' ');
        sql.push_str(READ_ONLY_SQL);
    }
    sql
}

/// If `text` has more than `max_chars` characters, return the byte index at
/// which to cut it so exactly `max_chars` characters remain (always a UTF-8
/// character boundary). `None` when no truncation is needed.
fn truncation_index(text: &str, max_chars: usize) -> Option<usize> {
    text.char_indices()
        .nth(max_chars)
        .map(|(byte_idx, _)| byte_idx)
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// Best-effort command tag for statements executed over the simple query
/// protocol (tokio-postgres only exposes the affected-row count, not the raw
/// tag text).
fn command_tag(leading: &[String], rows: u64) -> String {
    let first = leading.first().map(String::as_str).unwrap_or("OK");
    match first {
        "INSERT" => format!("INSERT 0 {rows}"),
        "UPDATE" | "DELETE" | "MERGE" | "COPY" => format!("{first} {rows}"),
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "REFRESH" | "LOCK" | "REINDEX" | "CLUSTER"
        | "COMMENT" | "GRANT" | "REVOKE" | "SECURITY" | "IMPORT" => match leading.get(1) {
            Some(second) => format!("{first} {second}"),
            None => first.to_string(),
        },
        _ => first.to_string(),
    }
}

fn rows_affected_for(first: &str, rows: u64) -> Option<u64> {
    match first {
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY" => Some(rows),
        _ => None,
    }
}

/// State collected while draining one result set of the simple query stream.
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

    /// Store one row's cells (already converted to text, `None` = NULL).
    ///
    /// Rows beyond `max_rows` are not stored; they only set `has_more`, which
    /// keeps memory bounded while the caller keeps draining the stream.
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

/// Prefix of the single message sent by `execute_read`.
const READ_PREFIX: &str = "SET LOCAL transaction_read_only = on;\n";

/// Make a server error position relative to the statement after `prefix_chars`.
fn without_prefix(error: DbError, prefix_chars: u32) -> DbError {
    match error {
        DbError::Database {
            message,
            code,
            detail,
            hint,
            position,
        } => DbError::Database {
            message,
            code,
            detail,
            hint,
            position: position.and_then(|p| p.checked_sub(prefix_chars).filter(|p| *p > 0)),
        },
        other => other,
    }
}

/// Distinct `(table oid, attribute number)` pairs, as two parallel lists.
fn distinct_attributes(pairs: &[Option<(u32, i16)>]) -> (Vec<u32>, Vec<i16>) {
    let mut seen = HashSet::new();
    pairs
        .iter()
        .flatten()
        .copied()
        .filter(|pair| seen.insert(*pair))
        .unzip()
}

/// Normalised statement list for `execute_query`: non-empty statements joined
/// by `";\n"`, so protocol messages map one-to-one to statements (PostgreSQL
/// would emit `EmptyQueryResponse` for empty statements otherwise).
struct NormalizedStatement {
    leading: Vec<String>,
}

impl PgSession {
    async fn start(
        profile: &ConnectionProfile,
        connected: Connected,
    ) -> Result<Arc<dyn DbSession>, DbError> {
        let Connected {
            client,
            connection_task,
            cancel_tls,
            tunnel,
        } = connected;
        let cancel_token = client.cancel_token();
        let init = init_sql(profile);
        if let Err(error) = client.batch_execute(&init).await {
            connection_task.abort();
            if let Some(tunnel) = &tunnel {
                let _ = tunnel.close().await;
            }
            return Err(map_connect_error(&error));
        }
        Ok(Arc::new(PgSession {
            client,
            cancel_token,
            cancel_tls,
            tunnel,
            cancel_host: profile.host.clone(),
            cancel_port: profile.port,
            read_only: AtomicBool::new(profile.access_mode().is_read_only()),
            closed: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            connection_task: Mutex::new(Some(connection_task)),
            statement_timeout_ms: AtomicU64::new(profile.statement_timeout_ms),
        }))
    }

    async fn cancel_over_stream<S>(&self, stream: S) -> Result<(), DbError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let outcome = match &self.cancel_tls {
            CancelTls::None => self.cancel_token.cancel_query_raw(stream, NoTls).await,
            CancelTls::Rustls(connector) => {
                let mut connector = connector.clone();
                let tls = make_rustls_connect(&mut connector, &self.cancel_host, &stream)?;
                self.cancel_token.cancel_query_raw(stream, tls).await
            }
        };
        outcome.map_err(|error| map_connect_error(&error))
    }

    fn map_error(&self, err: &tokio_postgres::Error) -> DbError {
        map_pg_error(err, Some(&self.cancel_requested))
    }

    fn ensure_open(&self) -> Result<(), DbError> {
        if self.closed.load(Ordering::SeqCst) {
            Err(DbError::Connection("session closed".into()))
        } else {
            Ok(())
        }
    }

    fn take_task(&self) -> Option<JoinHandle<()>> {
        match self.connection_task.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }

    fn begin_operation(&self) -> Result<Instant, DbError> {
        self.ensure_open()?;
        self.cancel_requested.store(false, Ordering::SeqCst);
        Ok(Instant::now())
    }

    /// Whether an explicit transaction is open (or cannot be ruled out): only
    /// then does the transaction start differ from the statement start.
    async fn in_transaction(&self) -> bool {
        let messages = self
            .client
            .simple_query("SELECT pg_catalog.now() <> pg_catalog.statement_timestamp()")
            .await;
        match messages {
            Ok(messages) => !messages.iter().any(|message| {
                matches!(message, SimpleQueryMessage::Row(row) if row.get(0) == Some("f"))
            }),
            Err(_) => true,
        }
    }

    /// Send `script` as one simple-query message and collect one result per
    /// statement in `normalized`.
    async fn run_script(
        &self,
        script: &str,
        normalized: &[NormalizedStatement],
        max_rows: usize,
        max_cell_chars: usize,
    ) -> Result<Vec<StatementResult>, DbError> {
        let mut stream = Box::pin(
            self.client
                .simple_query_raw(script)
                .await
                .map_err(|e| self.map_error(&e))?,
        );

        let mut results: Vec<StatementResult> = Vec::with_capacity(normalized.len());
        let mut statement_index = 0usize;
        let mut columns: Option<Vec<ResultColumn>> = None;
        let mut batch = RowBatch::new(max_rows, max_cell_chars);

        while let Some(message) = stream.next().await {
            let message = message.map_err(|e| self.map_error(&e))?;
            match message {
                SimpleQueryMessage::RowDescription(described) => {
                    columns = Some(
                        described
                            .iter()
                            .map(|column| ResultColumn {
                                name: column.name().to_string(),
                                // The simple query protocol does not expose type names.
                                type_name: None,
                            })
                            .collect(),
                    );
                    batch = RowBatch::new(max_rows, max_cell_chars);
                }
                SimpleQueryMessage::Row(row) => {
                    let column_count = columns.as_ref().map_or(0, Vec::len);
                    if columns.is_none() {
                        return Err(DbError::Internal(
                            "postgres sent a row without a row description".into(),
                        ));
                    }
                    // Once `max_rows` is reached, RowBatch keeps counting
                    // `has_more` and discards cell contents; the stream is still
                    // drained so memory stays bounded and the connection stays
                    // usable for the next statement.
                    let cells = (0..column_count).map(|idx| row.get(idx).map(str::to_string));
                    batch.push_row(cells);
                }
                SimpleQueryMessage::CommandComplete(affected) => {
                    let index = statement_index;
                    statement_index += 1;
                    let leading: &[String] = normalized
                        .get(index)
                        .map(|stmt| stmt.leading.as_slice())
                        .unwrap_or(&[]);
                    let first = leading.first().map(String::as_str).unwrap_or("");
                    match columns.take() {
                        Some(cols) => {
                            let finished = std::mem::replace(
                                &mut batch,
                                RowBatch::new(max_rows, max_cell_chars),
                            );
                            results.push(StatementResult::Rows {
                                statement_index: index,
                                result: finished.finish(cols),
                            });
                        }
                        None => {
                            batch = RowBatch::new(max_rows, max_cell_chars);
                            results.push(StatementResult::Command {
                                statement_index: index,
                                tag: command_tag(leading, affected),
                                rows_affected: rows_affected_for(first, affected),
                            });
                        }
                    }
                }
                _ => {
                    // `SimpleQueryMessage` is #[non_exhaustive]; ignore future variants.
                }
            }
        }

        if statement_index != normalized.len() {
            return Err(DbError::Internal(format!(
                "incomplete result stream: expected {} statement results, got {statement_index}",
                normalized.len()
            )));
        }
        Ok(results)
    }

    /// Apply the read-only / confirmation guardrails shared by `execute_query`
    /// and `export_query`.
    fn guard_user_sql(
        &self,
        sql: &str,
        export: bool,
        confirmed_dangerous: bool,
    ) -> Result<(), DbError> {
        check_user_sql(self.access_mode(), sql, export, confirmed_dangerous)
    }
}

/// Session-independent part of [`PgSession::guard_user_sql`]. A confirmation
/// only lifts the danger check of read-write queries, never the read-only
/// check or the export restriction.
fn check_user_sql(
    access_mode: AccessMode,
    sql: &str,
    export: bool,
    confirmed_dangerous: bool,
) -> Result<(), DbError> {
    if access_mode.is_read_only() {
        sql_guard::check_read_only(sql)?;
        return Ok(());
    }
    let dangers = sql_guard::detect_dangers(sql);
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

fn danger_label(kind: DangerKind) -> &'static str {
    match kind {
        DangerKind::Drop => "DROP",
        DangerKind::Truncate => "TRUNCATE",
        DangerKind::DeleteWithoutWhere => "DELETE without WHERE",
        DangerKind::UpdateWithoutWhere => "UPDATE without WHERE",
    }
}

impl Drop for PgSession {
    fn drop(&mut self) {
        if let Some(handle) = self.take_task() {
            handle.abort();
        }
    }
}

#[async_trait]
impl DbSession for PgSession {
    fn kind(&self) -> DbKind {
        DbKind::Postgres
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
        if mode.is_read_only() {
            // Refuse while an explicit transaction with writes is open: the
            // read-only session characteristics would reject its COMMIT /
            // ROLLBACK and strand the transaction.
            let row = self
                .client
                .query_one("SELECT pg_catalog.txid_current_if_assigned()::text", &[])
                .await
                .map_err(|e| self.map_error(&e))?;
            let txid: Option<String> = row.try_get(0).map_err(|e| self.map_error(&e))?;
            if txid.is_some() {
                return Err(DbError::InvalidInput(
                    "commit or roll back the open transaction before switching to read-only".into(),
                ));
            }
            self.client
                .batch_execute(READ_ONLY_SQL)
                .await
                .map_err(|e| self.map_error(&e))?;
        } else {
            self.client
                .batch_execute(READ_WRITE_SQL)
                .await
                .map_err(|e| self.map_error(&e))?;
        }
        self.read_only.store(mode.is_read_only(), Ordering::SeqCst);
        Ok(())
    }

    async fn server_info(&self) -> Result<ServerInfo, DbError> {
        self.ensure_open()?;
        let row = self
            .client
            .query_one(
                "SELECT pg_catalog.current_setting('server_version') AS version, \
                        pg_catalog.current_database()::text AS database, \
                        current_user::text AS db_user",
                &[],
            )
            .await
            .map_err(|e| self.map_error(&e))?;
        Ok(ServerInfo {
            kind: DbKind::Postgres,
            version: row.try_get("version").map_err(|e| self.map_error(&e))?,
            database: row.try_get("database").map_err(|e| self.map_error(&e))?,
            user: row.try_get("db_user").map_err(|e| self.map_error(&e))?,
            access_mode: self.access_mode(),
        })
    }

    async fn ping(&self) -> Result<Duration, DbError> {
        self.ensure_open()?;
        let started = Instant::now();
        self.client
            .simple_query("SELECT 1")
            .await
            .map_err(|e| self.map_error(&e))?;
        Ok(started.elapsed())
    }

    async fn list_schemas(&self, include_system: bool) -> Result<Vec<SchemaInfo>, DbError> {
        self.ensure_open()?;
        introspect::list_schemas(&self.client, include_system)
            .await
            .map_err(|e| self.map_error(&e))
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        self.ensure_open()?;
        introspect::list_tables(&self.client, schema)
            .await
            .map_err(|e| self.map_error(&e))
    }

    async fn get_table_schema(&self, table: &TableRef) -> Result<TableSchema, DbError> {
        self.ensure_open()?;
        introspect::get_table_schema(&self.client, &table.schema, &table.name)
            .await
            .map_err(|e| self.map_error(&e))?
            .ok_or_else(|| DbError::NotFound(format!("{}.{}", table.schema, table.name)))
    }

    async fn get_rows(&self, req: &RowsRequest, limits: &QueryLimits) -> Result<RowsPage, DbError> {
        let started = self.begin_operation()?;

        let qualified = format!("{}.{}", req.table.schema, req.table.name);
        let meta = introspect::find_table(&self.client, &req.table.schema, &req.table.name)
            .await
            .map_err(|e| self.map_error(&e))?
            .ok_or_else(|| DbError::NotFound(qualified.clone()))?;
        let primary_key = introspect::fetch_primary_key(&self.client, meta.oid)
            .await
            .map_err(|e| self.map_error(&e))?;
        let mut columns = introspect::fetch_columns(&self.client, meta.oid)
            .await
            .map_err(|e| self.map_error(&e))?;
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

        // Tables can exist without any columns (`CREATE TABLE t ()`).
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

        // Resolve ORDER BY: explicit sort (validated against the columns) or
        // the primary key ascending when one exists.
        for spec in &req.sort {
            if !columns.iter().any(|column| column.name == spec.column) {
                return Err(DbError::InvalidInput(format!(
                    "unknown sort column `{}` for {qualified}",
                    spec.column
                )));
            }
        }
        let order_sql = order_by_parts(SqlDialect::Postgres, &req.sort, &primary_key)?;

        // SELECT list: every column is cast to text and already cut to
        // `max_cell_chars + 1` characters by the server; the extra character
        // lets us detect (and record) truncation.
        let max_chars = limits.effective_max_cell_chars();
        let left_count: i32 = i32::try_from(max_chars.saturating_add(1)).unwrap_or(i32::MAX);
        let mut select_sql = String::new();
        for (idx, column) in columns.iter().enumerate() {
            if idx > 0 {
                select_sql.push_str(", ");
            }
            let quoted = quote_ident(&column.name)?;
            // `pg_catalog.` prefix prevents search_path hijacking of `left()`.
            let _ = write!(
                select_sql,
                "pg_catalog.left(t.{quoted}::text, $1) AS {quoted}"
            );
        }

        let mut sql = format!(
            "SELECT {select_sql} FROM {}.{} AS t",
            quote_ident(&req.table.schema)?,
            quote_ident(&req.table.name)?
        );

        let left_param = left_count;
        let filter_param = filter_pattern(req);
        let fetch_limit: i64 = i64::from(limit) + 1;
        let offset_param: i64 = i64::try_from(offset).unwrap_or(i64::MAX);

        let mut params: Vec<&(dyn ToSql + Sync)> = vec![&left_param];
        let mut next_param = 2usize;
        if let Some(filter) = &filter_param {
            // The Postgres predicate matches the whole row, so no column list.
            let placeholder = format!("${next_param}");
            let predicate = filter_predicate(SqlDialect::Postgres, &[], &placeholder)?;
            let _ = write!(sql, " WHERE {predicate}");
            params.push(filter);
            next_param += 1;
        }
        if !order_sql.is_empty() {
            sql.push_str(" ORDER BY ");
            sql.push_str(&order_sql.join(", "));
        }
        let _ = write!(
            sql,
            " LIMIT ${next_param} OFFSET ${}",
            next_param.saturating_add(1)
        );
        params.push(&fetch_limit);
        params.push(&offset_param);

        let fetched = self
            .client
            .query(sql.as_str(), &params)
            .await
            .map_err(|e| self.map_error(&e))?;

        let column_count = columns.len();
        let mut batch = RowBatch::new(limit as usize, max_chars);
        for row in &fetched {
            let cells = (0..column_count)
                .map(|idx| row.try_get::<_, Option<String>>(idx))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| self.map_error(&e))?;
            batch.push_row(cells);
        }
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

        let spans = sql_guard::split_statements(&req.sql);
        if spans.is_empty() {
            return Ok(QueryOutcome {
                results: Vec::new(),
                elapsed_ms: elapsed_ms(started),
            });
        }

        let mut normalized: Vec<NormalizedStatement> = Vec::with_capacity(spans.len());
        let mut script = String::new();
        for (idx, span) in spans.iter().enumerate() {
            let text = span.as_str(&req.sql);
            if idx > 0 {
                script.push_str(";\n");
            }
            script.push_str(text);
            normalized.push(NormalizedStatement {
                leading: sql_guard::leading_words(text),
            });
        }

        let max_rows = limits.clamp_requested_rows(req.max_rows);
        let max_cell_chars = limits.effective_max_cell_chars();
        let results = self
            .run_script(&script, &normalized, max_rows, max_cell_chars)
            .await?;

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
        let statement = single_read_statement(sql, SqlDialect::Postgres)?;
        self.ensure_open()?;
        // A failed prepare would abort the user's transaction.
        if self.in_transaction().await {
            return Ok(Vec::new());
        }
        // Errors are mapped without the cancel flag, which belongs to the
        // running query.
        let prepared = self
            .client
            .prepare(statement)
            .await
            .map_err(|e| map_pg_error(&e, None))?;
        let pairs: Vec<Option<(u32, i16)>> = prepared
            .columns()
            .iter()
            .map(|column| column.table_oid().zip(column.column_id()))
            .collect();
        let (oids, attributes) = distinct_attributes(&pairs);
        let mut sources = HashMap::new();
        if !oids.is_empty() {
            let rows = self
                .client
                .query(
                    "SELECT s.o, s.a, n.nspname::text, c.relname::text, a.attname::text \
                     FROM ROWS FROM (pg_catalog.unnest($1::oid[]), \
                                     pg_catalog.unnest($2::int2[])) AS s(o, a) \
                     JOIN pg_catalog.pg_class c ON c.oid = s.o \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_catalog.pg_attribute a \
                       ON a.attrelid = s.o AND a.attnum = s.a AND NOT a.attisdropped",
                    &[&oids, &attributes],
                )
                .await
                .map_err(|e| map_pg_error(&e, None))?;
            for row in &rows {
                let read = |e: tokio_postgres::Error| map_pg_error(&e, None);
                let key: (u32, i16) =
                    (row.try_get(0).map_err(read)?, row.try_get(1).map_err(read)?);
                let source = ColumnSource {
                    table: TableRef {
                        schema: row.try_get(2).map_err(read)?,
                        name: row.try_get(3).map_err(read)?,
                    },
                    column: row.try_get(4).map_err(read)?,
                };
                sources.insert(key, source);
            }
        }
        Ok(pairs
            .iter()
            .map(|pair| pair.and_then(|key| sources.get(&key).cloned()))
            .collect())
    }

    async fn execute_read(
        &self,
        sql: &str,
        max_rows: Option<usize>,
        limits: &QueryLimits,
    ) -> Result<QueryOutcome, DbError> {
        let statement = single_read_statement(sql, SqlDialect::Postgres)?;
        let started = self.begin_operation()?;
        if self.in_transaction().await {
            return Err(DbError::InvalidInput(OPEN_TRANSACTION_MESSAGE.into()));
        }
        // One message is one implicit transaction: it ends with the message,
        // also on error, and takes the read-only setting with it.
        let script = format!("{READ_PREFIX}{statement}");
        let normalized = [READ_PREFIX, statement].map(|text| NormalizedStatement {
            leading: sql_guard::leading_words(text),
        });
        let mut results = self
            .run_script(
                &script,
                &normalized,
                limits.clamp_requested_rows(max_rows),
                limits.effective_max_cell_chars(),
            )
            .await
            .map_err(|e| without_prefix(e, READ_PREFIX.len() as u32))?;
        results.remove(0);
        for result in &mut results {
            match result {
                StatementResult::Rows {
                    statement_index, ..
                }
                | StatementResult::Command {
                    statement_index, ..
                } => *statement_index = 0,
            }
        }
        let elapsed = elapsed_ms(started);
        tracing::debug!(elapsed_ms = elapsed, "execute_read");
        Ok(QueryOutcome {
            results,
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
        self.client
            .batch_execute(sql)
            .await
            .map_err(|e| self.map_error(&e))
    }

    async fn export_query(
        &self,
        sql: &str,
        format: ExportFormat,
        sink: &mut (dyn Write + Send),
    ) -> Result<u64, DbError> {
        let started = self.begin_operation()?;
        self.guard_user_sql(sql, true, false)?;

        let spans = sql_guard::split_statements(sql);
        let mut writer = ExportWriter::new(format, sink);
        if spans.is_empty() {
            writer.finish()?;
            return Ok(0);
        }
        let script = spans
            .iter()
            .map(|span| span.as_str(sql))
            .collect::<Vec<_>>()
            .join(";\n");

        let mut stream = Box::pin(
            self.client
                .simple_query_raw(&script)
                .await
                .map_err(|e| self.map_error(&e))?,
        );

        let mut columns: Option<Vec<String>> = None;
        let mut rows_written: u64 = 0;
        // `exporting`: currently writing rows of the chosen result set.
        // `export_finished`: the first result set that had rows was exported.
        let mut exporting = false;
        let mut export_finished = false;

        while let Some(message) = stream.next().await {
            let message = message.map_err(|e| self.map_error(&e))?;
            match message {
                SimpleQueryMessage::RowDescription(described) => {
                    if !export_finished && !exporting {
                        columns = Some(
                            described
                                .iter()
                                .map(|column| column.name().to_string())
                                .collect(),
                        );
                    }
                }
                SimpleQueryMessage::Row(row) => {
                    if !export_finished {
                        let names = columns.as_deref().unwrap_or(&[]);
                        if !exporting {
                            writer.begin(names)?;
                            exporting = true;
                        }
                        let cells: Vec<Option<&str>> =
                            (0..names.len()).map(|idx| row.get(idx)).collect();
                        writer.write_row(&cells)?;
                        rows_written += 1;
                    }
                }
                SimpleQueryMessage::CommandComplete(_) => {
                    if exporting {
                        exporting = false;
                        export_finished = true;
                    }
                    columns = None;
                }
                _ => {}
            }
        }

        writer.finish()?;
        let elapsed = elapsed_ms(started);
        tracing::debug!(elapsed_ms = elapsed, rows = rows_written, "export_query");
        Ok(rows_written)
    }

    async fn set_statement_timeout(&self, ms: u64) -> Result<(), DbError> {
        self.ensure_open()?;
        // `ms` is formatted from a u64 as decimal digits only: no injection.
        let sql = format!("SET statement_timeout = {ms}");
        self.client
            .batch_execute(&sql)
            .await
            .map_err(|e| self.map_error(&e))?;
        self.statement_timeout_ms.store(ms, Ordering::SeqCst);
        Ok(())
    }

    async fn cancel_query(&self) -> Result<(), DbError> {
        self.ensure_open()?;
        self.cancel_requested.store(true, Ordering::SeqCst);
        let outcome = if let Some(tunnel) = &self.tunnel {
            match tunnel
                .open_stream(&self.cancel_host, self.cancel_port)
                .await
            {
                Ok(stream) => self.cancel_over_stream(stream).await,
                Err(err) => Err(err),
            }
        } else {
            let outcome = match &self.cancel_tls {
                CancelTls::None => self.cancel_token.cancel_query(NoTls).await,
                CancelTls::Rustls(connector) => {
                    self.cancel_token.cancel_query(connector.clone()).await
                }
            };
            outcome.map_err(|error| map_connect_error(&error))
        };
        match outcome {
            Ok(()) => Ok(()),
            Err(error) => {
                self.cancel_requested.store(false, Ordering::SeqCst);
                Err(error)
            }
        }
    }

    async fn disconnect(&self) -> Result<(), DbError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(handle) = self.take_task() {
            handle.abort();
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

    const DANGEROUS: [&str; 4] = [
        "DROP TABLE t",
        "TRUNCATE t",
        "DELETE FROM t",
        "UPDATE t SET a = 1",
    ];

    #[test]
    fn confirmed_dangerous_sql_runs_on_read_write_sessions() {
        for sql in DANGEROUS {
            let outcome = check_user_sql(AccessMode::ReadWrite, sql, false, true);
            assert!(outcome.is_ok(), "{sql}: {outcome:?}");
        }
    }

    #[test]
    fn unconfirmed_dangerous_sql_requires_confirmation() {
        for sql in DANGEROUS {
            let outcome = check_user_sql(AccessMode::ReadWrite, sql, false, false);
            assert!(
                matches!(&outcome, Err(DbError::ConfirmationRequired { dangers }) if dangers.len() == 1),
                "{sql}: {outcome:?}"
            );
        }
        for sql in ["SELECT 1", "DELETE FROM t WHERE id = 1"] {
            let outcome = check_user_sql(AccessMode::ReadWrite, sql, false, false);
            assert!(outcome.is_ok(), "{sql}: {outcome:?}");
        }
    }

    #[test]
    fn confirmation_does_not_lift_read_only() {
        for sql in DANGEROUS.into_iter().chain(["INSERT INTO t VALUES (1)"]) {
            let expected = sql_guard::check_read_only(sql).unwrap_err().to_string();
            let outcome = check_user_sql(AccessMode::ReadOnly, sql, false, true);
            assert_eq!(outcome.unwrap_err().to_string(), expected, "{sql}");
        }
        assert!(check_user_sql(AccessMode::ReadOnly, "SELECT 1", false, true).is_ok());
    }

    #[test]
    fn exports_refuse_dangerous_sql_even_when_confirmed() {
        for sql in DANGEROUS {
            for confirmed in [false, true] {
                let outcome = check_user_sql(AccessMode::ReadWrite, sql, true, confirmed);
                assert!(
                    matches!(outcome, Err(DbError::InvalidInput(_))),
                    "{sql}: {outcome:?}"
                );
            }
        }
        assert!(check_user_sql(AccessMode::ReadWrite, "SELECT 1", true, false).is_ok());
    }

    #[test]
    fn error_positions_lose_the_read_prefix() {
        let at = |position| DbError::Database {
            message: "m".into(),
            code: None,
            detail: None,
            hint: None,
            position,
        };
        let prefix = READ_PREFIX.len() as u32;
        let shifted = |position| match without_prefix(at(position), prefix) {
            DbError::Database { position, .. } => position,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(shifted(Some(prefix + 8)), Some(8));
        assert_eq!(shifted(Some(3)), None);
        assert_eq!(shifted(None), None);
    }

    #[test]
    fn attribute_pairs_are_deduplicated() {
        let pairs = [Some((1, 2)), None, Some((1, 2)), Some((3, 1))];
        assert_eq!(distinct_attributes(&pairs), (vec![1, 3], vec![2, 1]));
    }

    fn profile(read_only: bool) -> ConnectionProfile {
        ConnectionProfile {
            id: uuid::Uuid::new_v4(),
            name: "local".into(),
            kind: DbKind::Postgres,
            host: "localhost".into(),
            port: 5432,
            database: "postgres".into(),
            username: "postgres".into(),
            ssl: crate::config::SslConfig::default(),
            read_only,
            statement_timeout_ms: 1234,
            connect_timeout_ms: 0,
            tab_label: None,
            tab_color: None,
            ssh_tunnel: None,
        }
    }

    #[test]
    fn init_sql_sets_timeouts_and_encodings() {
        let rw = init_sql(&profile(false));
        assert!(rw.contains("SET statement_timeout = 1234"));
        assert!(rw.contains("SET standard_conforming_strings = on"));
        assert!(rw.contains("SET client_encoding = 'UTF8'"));
        assert!(!rw.contains("READ ONLY"));

        let ro = init_sql(&profile(true));
        assert!(ro.contains("SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"));
        assert!(ro.contains("SET default_transaction_read_only = on"));
        assert!(ro.ends_with(READ_ONLY_SQL));

        assert!(READ_WRITE_SQL.contains("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE"));
        assert!(READ_WRITE_SQL.contains("SET default_transaction_read_only = off"));
    }

    #[test]
    fn build_config_uses_profile_fields() {
        let secret = SecretString::from("s3cr3t".to_string());
        let config = build_pg_config(&profile(false), Some(&secret));
        let hosts = config.get_hosts();
        assert_eq!(hosts.len(), 1);
        let ports = config.get_ports();
        assert_eq!(ports, [5432]);
        assert_eq!(config.get_dbname(), Some("postgres"));
        assert_eq!(config.get_user(), Some("postgres"));
        assert!(config.get_application_name() == Some("Nullpunkt"));
        assert_eq!(
            config.get_ssl_mode(),
            tokio_postgres::config::SslMode::Prefer
        );
        assert!(config.get_connect_timeout().is_none());

        let without = build_pg_config(&profile(false), None);
        assert!(without.get_password().is_none());
    }

    #[test]
    fn truncation_index_is_char_boundary_safe() {
        assert_eq!(truncation_index("abc", 3), None);
        assert_eq!(truncation_index("abc", 4), None);
        assert_eq!(truncation_index("abcd", 3), Some(3));
        assert_eq!(truncation_index("äöü😀x", 3), Some("äöü".len()));
        assert_eq!(truncation_index("äöü😀", 3), Some("äöü".len()));
        assert_eq!(truncation_index("äöü😀", 4), None);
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
        // Row two exceeds max_rows: dropped, but flags has_more.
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
    fn command_tags() {
        let leading = |s: &str| sql_guard::leading_words(s);
        assert_eq!(
            command_tag(&leading("INSERT INTO t VALUES (1)"), 5),
            "INSERT 0 5"
        );
        assert_eq!(command_tag(&leading("UPDATE t SET a=1"), 3), "UPDATE 3");
        assert_eq!(command_tag(&leading("DELETE FROM t"), 2), "DELETE 2");
        assert_eq!(
            command_tag(&leading("CREATE TABLE x (id int)"), 0),
            "CREATE TABLE"
        );
        assert_eq!(command_tag(&leading("BEGIN"), 0), "BEGIN");
        assert_eq!(command_tag(&leading("SET statement_timeout = 1"), 0), "SET");
        assert_eq!(command_tag(&[], 0), "OK");
    }

    #[test]
    fn rows_affected_only_for_dml() {
        assert_eq!(rows_affected_for("INSERT", 5), Some(5));
        assert_eq!(rows_affected_for("UPDATE", 3), Some(3));
        assert_eq!(rows_affected_for("DELETE", 2), Some(2));
        assert_eq!(rows_affected_for("CREATE", 0), None);
        assert_eq!(rows_affected_for("BEGIN", 0), None);
        assert_eq!(rows_affected_for("SET", 0), None);
    }

    #[test]
    fn danger_labels() {
        assert_eq!(danger_label(DangerKind::Drop), "DROP");
        assert_eq!(danger_label(DangerKind::Truncate), "TRUNCATE");
        assert!(
            danger_label(DangerKind::DeleteWithoutWhere).contains("DELETE"),
            "DELETE label"
        );
        assert!(
            danger_label(DangerKind::UpdateWithoutWhere).contains("UPDATE"),
            "UPDATE label"
        );
    }
}
