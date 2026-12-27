//! MCP tool definitions and logic.
//!
//! Every function takes `&AppState` + `&McpState` so the tools are unit-testable
//! without a UI shell. Tools only see profiles the user exposed for MCP; any other
//! (or unknown) `connectionId` gets the same generic error. Read-only SQL is
//! executed on dedicated forced-read-only sessions; `propose_query` never
//! executes anything.

use std::collections::HashMap;
use std::sync::Arc;

use db_core::{
    ConnectionProfile, DbError, DbSession, QueryLimits, QueryOutcome, QueryRequest, SecretStore,
    SqlDialect, StatementKind, StatementResult, TableRef, check_read_only_with, classify_with,
    detect_dangers_with, split_statements_with,
};
use secrecy::SecretString;
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{MCP_STATEMENT_TIMEOUT_CAP_MS, McpState, now_millis};
use crate::dto::{McpProposal, McpUiEvent};
use crate::state::AppState;

/// Generic error for unknown or non-exposed connection ids.
pub const CONNECTION_NOT_FOUND: &str = "connection not found or not enabled for MCP";
/// Hard cap on the serialized JSON text returned by `run_readonly_query`.
pub(crate) const MAX_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_CELL_CHARS: usize = 2000;
const DEFAULT_MAX_ROWS: usize = 100;
const MAX_ROWS: usize = 1000;
const PROPOSE_MAX_SQL_BYTES: usize = 256 * 1024;
const PROPOSE_MAX_TITLE_CHARS: usize = 120;
const PROPOSE_MAX_EXPLANATION_CHARS: usize = 4000;
const PROPOSE_NOTE: &str =
    "The query was shown to the user in Nullpunkt. It has NOT been executed.";
const NO_OPEN_SESSION: &str = "No open Nullpunkt session for this connection. Ask the user to connect to it in Nullpunkt first.";
const UI_NOT_READY: &str = "Nullpunkt UI is not ready";

/// Result of one tool call plus context for the UI activity log.
#[derive(Debug, Clone)]
pub struct ToolCallOutput {
    pub text: String,
    pub is_error: bool,
    pub connection_name: Option<String>,
    pub sql: Option<String>,
}

impl ToolCallOutput {
    fn ok_text(text: String) -> Self {
        Self {
            text,
            is_error: false,
            connection_name: None,
            sql: None,
        }
    }

    fn ok_json<T: Serialize>(value: &T) -> Self {
        match serde_json::to_string(value) {
            Ok(text) => Self::ok_text(text),
            Err(err) => Self::error(format!("Failed to serialize tool result: {err}")),
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            text: message.into(),
            is_error: true,
            connection_name: None,
            sql: None,
        }
    }

    fn with_connection(mut self, connection_name: Option<String>) -> Self {
        self.connection_name = connection_name;
        self
    }

    fn with_sql(mut self, sql: Option<String>) -> Self {
        self.sql = sql;
        self
    }
}

/// JSON Schemas for `tools/list`.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "list_connections",
            "description": "List database connections the user has exposed to MCP. Returns each connection's id (profile UUID), name, kind, database, and openInApp (whether a Nullpunkt window session is currently open for it). Host, user and password are never returned.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "list_schemas",
            "description": "List schemas of an exposed database connection (on MySQL/MariaDB these are databases).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connectionId": {
                        "type": "string",
                        "description": "Connection id (profile UUID) from list_connections."
                    },
                    "includeSystem": {
                        "type": "boolean",
                        "description": "Include system schemas (default false)."
                    }
                },
                "required": ["connectionId"]
            }
        }),
        json!({
            "name": "list_tables",
            "description": "List tables, views and other relations in one schema of an exposed database connection (on MySQL/MariaDB a schema is a database).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connectionId": {
                        "type": "string",
                        "description": "Connection id (profile UUID) from list_connections."
                    },
                    "schema": {
                        "type": "string",
                        "description": "Schema name."
                    }
                },
                "required": ["connectionId", "schema"]
            }
        }),
        json!({
            "name": "describe_table",
            "description": "Describe a relation: columns, primary key, indexes and foreign keys.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connectionId": {
                        "type": "string",
                        "description": "Connection id (profile UUID) from list_connections."
                    },
                    "schema": {
                        "type": "string",
                        "description": "Schema name."
                    },
                    "table": {
                        "type": "string",
                        "description": "Table or view name."
                    }
                },
                "required": ["connectionId", "schema", "table"]
            }
        }),
        json!({
            "name": "run_readonly_query",
            "description": "Execute read-only SQL (SELECT, VALUES, TABLE, SHOW, EXPLAIN without ANALYZE, read-only WITH) on an exposed connection. Statements that are not read-only (INSERT, UPDATE, DELETE, DDL, transaction/session control, ...) are always rejected. Use propose_query to hand such SQL to the user for review instead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connectionId": {
                        "type": "string",
                        "description": "Connection id (profile UUID) from list_connections."
                    },
                    "sql": {
                        "type": "string",
                        "description": "Read-only SQL script."
                    },
                    "maxRows": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "default": 100,
                        "description": "Maximum rows returned per statement (default 100, clamped to 1..=1000)."
                    }
                },
                "required": ["connectionId", "sql"]
            }
        }),
        json!({
            "name": "list_editor_tabs",
            "description": "List SQL editor tabs currently mirrored from the Nullpunkt window whose connection is exposed to MCP. Returns tabId, title, connectionId, connectionName and sqlLength.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "get_editor_sql",
            "description": "Read the current SQL text of one mirrored SQL editor tab (only if its connection is exposed to MCP).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tabId": {
                        "type": "string",
                        "description": "Editor tab id from list_editor_tabs."
                    }
                },
                "required": ["tabId"]
            }
        }),
        json!({
            "name": "propose_query",
            "description": "Show a SQL proposal to the user in Nullpunkt for review. The backend NEVER executes it; the user runs it manually through the normal guarded query path. Provide exactly one of tabId (reuse an existing SQL tab) or connectionId (opens a new SQL tab on an open session for that connection). SQL may be any statement, including INSERT/UPDATE/DELETE/DDL.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": {
                        "type": "string",
                        "description": "SQL to propose (non-empty, at most 256 KiB)."
                    },
                    "title": {
                        "type": "string",
                        "description": "Optional short proposal title (at most 120 characters)."
                    },
                    "explanation": {
                        "type": "string",
                        "description": "Optional explanation shown to the user (at most 4000 characters)."
                    },
                    "tabId": {
                        "type": "string",
                        "description": "Target SQL editor tab id from list_editor_tabs."
                    },
                    "connectionId": {
                        "type": "string",
                        "description": "Connection id (profile UUID); requires an open Nullpunkt session for that connection."
                    }
                },
                "required": ["sql"]
            }
        }),
    ]
}

/// Dispatch one `tools/call` request.
pub async fn call_tool(app: &AppState, mcp: &McpState, name: &str, args: &Value) -> ToolCallOutput {
    let fallback_sql = if matches!(name, "run_readonly_query" | "propose_query") {
        args.get("sql").and_then(Value::as_str).map(str::to_string)
    } else {
        None
    };
    let Some(object) = args.as_object() else {
        return ToolCallOutput::error("Invalid arguments: arguments must be an object");
    };

    let mut output = match name {
        "list_connections" => list_connections(app, mcp).await,
        "list_schemas" => list_schemas(app, mcp, object).await,
        "list_tables" => list_tables(app, mcp, object).await,
        "describe_table" => describe_table(app, mcp, object).await,
        "run_readonly_query" => run_readonly_query(app, mcp, object).await,
        "list_editor_tabs" => list_editor_tabs(app, mcp).await,
        "get_editor_sql" => get_editor_sql(app, mcp, object).await,
        "propose_query" => propose_query(app, mcp, object).await,
        other => ToolCallOutput::error(format!("Unknown tool: {other}")),
    };
    if output.sql.is_none() {
        output.sql = fallback_sql;
    }
    output
}

// ---------------------------------------------------------------------------
// Argument helpers
// ---------------------------------------------------------------------------

fn required_str(args: &Map<String, Value>, key: &str) -> Result<String, ToolCallOutput> {
    match args.get(key) {
        None | Some(Value::Null) => Err(ToolCallOutput::error(format!(
            "Invalid arguments: missing required argument `{key}`"
        ))),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ToolCallOutput::error(format!(
            "Invalid arguments: `{key}` must be a string"
        ))),
    }
}

fn optional_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>, ToolCallOutput> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ToolCallOutput::error(format!(
            "Invalid arguments: `{key}` must be a string"
        ))),
    }
}

fn optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolCallOutput> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolCallOutput::error(format!(
            "Invalid arguments: `{key}` must be a boolean"
        ))),
    }
}

fn parse_max_rows(args: &Map<String, Value>) -> Result<usize, ToolCallOutput> {
    match args.get("maxRows") {
        None | Some(Value::Null) => Ok(DEFAULT_MAX_ROWS),
        Some(value) => match value.as_i64() {
            Some(number) => Ok(number.clamp(1, MAX_ROWS as i64) as usize),
            None if value.as_u64().is_some() => Ok(MAX_ROWS),
            None => Err(ToolCallOutput::error(
                "Invalid arguments: `maxRows` must be an integer",
            )),
        },
    }
}

async fn resolve_exposed_profile(
    app: &AppState,
    mcp: &McpState,
    args: &Map<String, Value>,
) -> Result<ConnectionProfile, ToolCallOutput> {
    let connection_id = match args.get("connectionId") {
        None | Some(Value::Null) => {
            return Err(ToolCallOutput::error(
                "Invalid arguments: missing required argument `connectionId`",
            ));
        }
        Some(Value::String(value)) => value,
        Some(_) => {
            return Err(ToolCallOutput::error(
                "Invalid arguments: `connectionId` must be a string",
            ));
        }
    };
    let Ok(profile_id) = Uuid::parse_str(connection_id) else {
        return Err(ToolCallOutput::error(CONNECTION_NOT_FOUND));
    };
    if !mcp.is_profile_exposed(profile_id) {
        return Err(ToolCallOutput::error(CONNECTION_NOT_FOUND));
    }
    match app.profiles.get(profile_id) {
        Ok(Some(profile)) => Ok(profile),
        Ok(None) => Err(ToolCallOutput::error(CONNECTION_NOT_FOUND)),
        Err(err) => Err(ToolCallOutput::error(err.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Session helpers
// ---------------------------------------------------------------------------

async fn secret_get(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<Option<SecretString>, DbError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.get(profile_id))
        .await
        .map_err(|err| DbError::Internal(format!("secret store task failed: {err}")))?
}

async fn secret_get_ssh(
    secrets: &Arc<dyn SecretStore>,
    profile_id: Uuid,
) -> Result<Option<SecretString>, DbError> {
    let store = Arc::clone(secrets);
    tokio::task::spawn_blocking(move || store.get_ssh(profile_id))
        .await
        .map_err(|err| DbError::Internal(format!("secret store task failed: {err}")))?
}

fn is_connection_error(err: &DbError) -> bool {
    matches!(err, DbError::Connection(_) | DbError::Tls(_))
}

async fn drop_broken_session(
    mcp: &McpState,
    profile_id: Uuid,
    session: &Arc<dyn DbSession>,
    err: &DbError,
) {
    if is_connection_error(err)
        && let Some(removed) = mcp.invalidate_session(profile_id, session).await
        && let Err(disconnect_err) = removed.disconnect().await
    {
        tracing::debug!(
            error_kind = disconnect_err.kind_str(),
            "MCP broken session disconnect failed"
        );
    }
}

/// Return the cached MCP session for `profile`, or connect a new dedicated
/// session forced to `read_only = true` with a capped statement timeout.
async fn ensure_session(
    app: &AppState,
    mcp: &McpState,
    profile: &ConnectionProfile,
) -> Result<Arc<dyn DbSession>, DbError> {
    if let Some(session) = mcp.cached_session(profile.id).await {
        return Ok(session);
    }
    let mut forced = profile.clone();
    forced.read_only = true;
    forced.statement_timeout_ms = match forced.statement_timeout_ms {
        0 => MCP_STATEMENT_TIMEOUT_CAP_MS,
        ms => ms.min(MCP_STATEMENT_TIMEOUT_CAP_MS),
    };
    forced.validate()?;
    let secret = secret_get(&app.secrets, profile.id).await?;
    let tunnel_enabled = forced
        .ssh_tunnel
        .as_ref()
        .is_some_and(|tunnel| tunnel.enabled);
    let ssh_secret = if tunnel_enabled {
        secret_get_ssh(&app.secrets, profile.id).await?
    } else {
        None
    };
    let driver = app.registry.get(forced.kind)?;
    let credentials = db_core::ConnectCredentials::new(secret.as_ref(), ssh_secret.as_ref());
    let session = driver.connect(&forced, credentials).await?;
    if let Some(existing) = mcp
        .insert_session_if_absent(profile.id, Arc::clone(&session))
        .await
    {
        if let Err(err) = session.disconnect().await {
            tracing::debug!(
                error_kind = err.kind_str(),
                "MCP duplicate session disconnect failed"
            );
        }
        return Ok(existing);
    }
    Ok(session)
}

async fn exposed_profile_for_session(
    app: &AppState,
    mcp: &McpState,
    session_id: Uuid,
) -> Option<(Uuid, ConnectionProfile)> {
    let profile_id = {
        let guard = app.sessions.read().await;
        guard.get(&session_id).map(|entry| entry.profile_id)
    }?;
    if !mcp.is_profile_exposed(profile_id) {
        return None;
    }
    let profile = app.profiles.get(profile_id).ok().flatten()?;
    Some((profile_id, profile))
}

async fn find_open_session_for_profile(app: &AppState, profile_id: Uuid) -> Option<Uuid> {
    let guard = app.sessions.read().await;
    guard
        .iter()
        .filter(|(_, entry)| entry.profile_id == profile_id)
        .map(|(session_id, _)| *session_id)
        .min()
}

// ---------------------------------------------------------------------------
// Tools
// ---------------------------------------------------------------------------

async fn list_connections(app: &AppState, mcp: &McpState) -> ToolCallOutput {
    let exposed = mcp.exposed_profile_ids();
    let open_in_app: std::collections::HashSet<Uuid> = {
        let guard = app.sessions.read().await;
        guard.values().map(|entry| entry.profile_id).collect()
    };
    let mut connections = Vec::new();
    for id in exposed {
        match app.profiles.get(id) {
            Ok(Some(profile)) => connections.push(json!({
                "id": profile.id,
                "name": profile.name,
                "kind": profile.kind,
                "database": profile.database,
                "openInApp": open_in_app.contains(&id),
            })),
            Ok(None) => {}
            Err(err) => return ToolCallOutput::error(err.to_string()),
        }
    }
    ToolCallOutput::ok_json(&connections)
}

async fn list_schemas(app: &AppState, mcp: &McpState, args: &Map<String, Value>) -> ToolCallOutput {
    let profile = match resolve_exposed_profile(app, mcp, args).await {
        Ok(profile) => profile,
        Err(out) => return out,
    };
    let connection_name = Some(profile.name.clone());
    let include_system = match optional_bool(args, "includeSystem") {
        Ok(value) => value.unwrap_or(false),
        Err(out) => return out.with_connection(connection_name),
    };
    let result = async {
        let session = ensure_session(app, mcp, &profile).await?;
        let result = session.list_schemas(include_system).await;
        if let Err(err) = &result {
            drop_broken_session(mcp, profile.id, &session, err).await;
        }
        result
    }
    .await;
    match result {
        Ok(schemas) => ToolCallOutput::ok_json(&schemas).with_connection(connection_name),
        Err(err) => ToolCallOutput::error(err.to_string()).with_connection(connection_name),
    }
}

async fn list_tables(app: &AppState, mcp: &McpState, args: &Map<String, Value>) -> ToolCallOutput {
    let profile = match resolve_exposed_profile(app, mcp, args).await {
        Ok(profile) => profile,
        Err(out) => return out,
    };
    let connection_name = Some(profile.name.clone());
    let schema = match required_str(args, "schema") {
        Ok(value) => value,
        Err(out) => return out.with_connection(connection_name),
    };
    let result = async {
        let session = ensure_session(app, mcp, &profile).await?;
        let result = session.list_tables(&schema).await;
        if let Err(err) = &result {
            drop_broken_session(mcp, profile.id, &session, err).await;
        }
        result
    }
    .await;
    match result {
        Ok(tables) => ToolCallOutput::ok_json(&tables).with_connection(connection_name),
        Err(err) => ToolCallOutput::error(err.to_string()).with_connection(connection_name),
    }
}

async fn describe_table(
    app: &AppState,
    mcp: &McpState,
    args: &Map<String, Value>,
) -> ToolCallOutput {
    let profile = match resolve_exposed_profile(app, mcp, args).await {
        Ok(profile) => profile,
        Err(out) => return out,
    };
    let connection_name = Some(profile.name.clone());
    let schema = match required_str(args, "schema") {
        Ok(value) => value,
        Err(out) => return out.with_connection(connection_name),
    };
    let table = match required_str(args, "table") {
        Ok(value) => value,
        Err(out) => return out.with_connection(connection_name),
    };
    let table_ref = TableRef {
        schema,
        name: table,
    };
    let result = async {
        let session = ensure_session(app, mcp, &profile).await?;
        let result = session.get_table_schema(&table_ref).await;
        if let Err(err) = &result {
            drop_broken_session(mcp, profile.id, &session, err).await;
        }
        result
    }
    .await;
    match result {
        Ok(schema) => ToolCallOutput::ok_json(&schema).with_connection(connection_name),
        Err(err) => ToolCallOutput::error(err.to_string()).with_connection(connection_name),
    }
}

async fn run_readonly_query(
    app: &AppState,
    mcp: &McpState,
    args: &Map<String, Value>,
) -> ToolCallOutput {
    let profile = match resolve_exposed_profile(app, mcp, args).await {
        Ok(profile) => profile,
        Err(out) => return out,
    };
    let connection_name = Some(profile.name.clone());
    let sql = match required_str(args, "sql") {
        Ok(value) => value,
        Err(out) => return out.with_connection(connection_name),
    };
    let sql_activity = Some(sql.clone());
    let max_rows = match parse_max_rows(args) {
        Ok(value) => value,
        Err(out) => {
            return out.with_connection(connection_name).with_sql(sql_activity);
        }
    };
    if sql.trim().is_empty() {
        return ToolCallOutput::error("Invalid arguments: `sql` must not be empty")
            .with_connection(connection_name)
            .with_sql(sql_activity);
    }

    // FIRST: reject non-read-only SQL before touching any session.
    if let Err(err) = check_read_only_with(&sql, profile.kind.dialect()) {
        let message = match err {
            DbError::ReadOnlyViolation {
                statement_index,
                reason,
            } => format!(
                "Rejected: statement {statement_index} is not read-only ({reason}). Nullpunkt only executes read-only SQL for MCP clients. Use propose_query to hand this statement to the user, who can review and run it in Nullpunkt."
            ),
            other => other.to_string(),
        };
        return ToolCallOutput::error(message)
            .with_connection(connection_name)
            .with_sql(sql_activity);
    }

    let limits = QueryLimits {
        max_rows,
        max_cell_chars: MAX_CELL_CHARS,
    };
    let request = QueryRequest {
        sql: sql.clone(),
        confirmed_dangerous: false,
        max_rows: Some(max_rows),
    };
    let result = async {
        let session = ensure_session(app, mcp, &profile).await?;
        let outcome = session.execute_query(&request, &limits).await;
        if let Err(err) = &outcome {
            drop_broken_session(mcp, profile.id, &session, err).await;
        }
        outcome
    }
    .await;

    let outcome = match result {
        Ok(outcome) => outcome,
        Err(err) => {
            return ToolCallOutput::error(err.to_string())
                .with_connection(connection_name)
                .with_sql(sql_activity);
        }
    };
    let mut output = McpQueryOutput::from_outcome(outcome);
    cap_output_size(&mut output, MAX_OUTPUT_BYTES);
    ToolCallOutput::ok_json(&output)
        .with_connection(connection_name)
        .with_sql(sql_activity)
}

async fn list_editor_tabs(app: &AppState, mcp: &McpState) -> ToolCallOutput {
    let tabs = mcp.tabs();
    let session_profiles: HashMap<Uuid, Uuid> = {
        let guard = app.sessions.read().await;
        guard
            .iter()
            .map(|(session_id, entry)| (*session_id, entry.profile_id))
            .collect()
    };
    let mut result = Vec::new();
    for tab in tabs {
        let Some(profile_id) = session_profiles.get(&tab.session_id).copied() else {
            continue;
        };
        if !mcp.is_profile_exposed(profile_id) {
            continue;
        }
        let profile = match app.profiles.get(profile_id) {
            Ok(Some(profile)) => profile,
            Ok(None) => continue,
            Err(err) => return ToolCallOutput::error(err.to_string()),
        };
        result.push(json!({
            "tabId": tab.tab_id,
            "title": tab.title,
            "connectionId": profile_id,
            "connectionName": profile.name,
            "sqlLength": tab.sql.chars().count(),
        }));
    }
    ToolCallOutput::ok_json(&result)
}

async fn get_editor_sql(
    app: &AppState,
    mcp: &McpState,
    args: &Map<String, Value>,
) -> ToolCallOutput {
    let tab_id = match required_str(args, "tabId") {
        Ok(value) => value,
        Err(out) => return out,
    };
    let Some(tab) = mcp.tab(&tab_id) else {
        return ToolCallOutput::error("Tab not found or not enabled for MCP");
    };
    let Some((_profile_id, profile)) = exposed_profile_for_session(app, mcp, tab.session_id).await
    else {
        return ToolCallOutput::error("Tab not found or not enabled for MCP");
    };
    ToolCallOutput::ok_json(&json!({
        "tabId": tab.tab_id,
        "sql": tab.sql,
    }))
    .with_connection(Some(profile.name))
}

fn classify_query(sql: &str, dialect: SqlDialect) -> (&'static str, Vec<db_core::Danger>) {
    let spans = split_statements_with(sql, dialect);
    let mut all_read = !spans.is_empty();
    let mut any_write = false;
    for span in &spans {
        match classify_with(span.as_str(sql), dialect) {
            StatementKind::Read => {}
            StatementKind::Write => {
                any_write = true;
                all_read = false;
            }
            _ => all_read = false,
        }
    }
    let classification = if all_read {
        "read"
    } else if any_write {
        "write"
    } else {
        "other"
    };
    (classification, detect_dangers_with(sql, dialect))
}

fn tool_error_with_sql(
    sql: &str,
    connection_name: Option<String>,
    message: impl Into<String>,
) -> ToolCallOutput {
    ToolCallOutput::error(message)
        .with_connection(connection_name)
        .with_sql(Some(sql.to_string()))
}

async fn propose_query(
    app: &AppState,
    mcp: &McpState,
    args: &Map<String, Value>,
) -> ToolCallOutput {
    let sql = match required_str(args, "sql") {
        Ok(value) => value,
        Err(out) => return out,
    };
    if sql.trim().is_empty() {
        return tool_error_with_sql(&sql, None, "Invalid arguments: `sql` must not be empty");
    }
    if sql.len() > PROPOSE_MAX_SQL_BYTES {
        return tool_error_with_sql(
            &sql,
            None,
            format!(
                "Query is too large: the maximum is {} KiB",
                PROPOSE_MAX_SQL_BYTES / 1024
            ),
        );
    }
    let title = match optional_str(args, "title") {
        Ok(value) => value,
        Err(out) => return out.with_sql(Some(sql)),
    };
    if let Some(title) = &title
        && title.chars().count() > PROPOSE_MAX_TITLE_CHARS
    {
        return tool_error_with_sql(
            &sql,
            None,
            format!("Title is too long: the maximum is {PROPOSE_MAX_TITLE_CHARS} characters"),
        );
    }
    let explanation = match optional_str(args, "explanation") {
        Ok(value) => value,
        Err(out) => return out.with_sql(Some(sql)),
    };
    if let Some(explanation) = &explanation
        && explanation.chars().count() > PROPOSE_MAX_EXPLANATION_CHARS
    {
        return tool_error_with_sql(
            &sql,
            None,
            format!(
                "Explanation is too long: the maximum is {PROPOSE_MAX_EXPLANATION_CHARS} characters"
            ),
        );
    }
    let tab_id = match optional_str(args, "tabId") {
        Ok(value) => value,
        Err(out) => return out.with_sql(Some(sql)),
    };
    let connection_id = match optional_str(args, "connectionId") {
        Ok(value) => value,
        Err(out) => return out.with_sql(Some(sql)),
    };

    let (target_session_id, target_tab_id, open_new_tab, connection_name, dialect) =
        match (tab_id, connection_id) {
            (Some(_), Some(_)) => {
                return tool_error_with_sql(
                    &sql,
                    None,
                    "Invalid arguments: provide exactly one of `tabId` or `connectionId`",
                );
            }
            (None, None) => {
                return tool_error_with_sql(
                    &sql,
                    None,
                    "Invalid arguments: provide either `tabId` or `connectionId`",
                );
            }
            (Some(tab_id), None) => {
                let Some(tab) = mcp.tab(&tab_id) else {
                    return tool_error_with_sql(&sql, None, "Tab not found or not enabled for MCP");
                };
                let Some((_profile_id, profile)) =
                    exposed_profile_for_session(app, mcp, tab.session_id).await
                else {
                    return tool_error_with_sql(&sql, None, "Tab not found or not enabled for MCP");
                };
                let dialect = profile.kind.dialect();
                (
                    tab.session_id,
                    Some(tab_id),
                    false,
                    Some(profile.name),
                    dialect,
                )
            }
            (None, Some(connection_id)) => {
                let Ok(profile_id) = Uuid::parse_str(&connection_id) else {
                    return tool_error_with_sql(&sql, None, CONNECTION_NOT_FOUND);
                };
                if !mcp.is_profile_exposed(profile_id) {
                    return tool_error_with_sql(&sql, None, CONNECTION_NOT_FOUND);
                }
                let profile = match app.profiles.get(profile_id) {
                    Ok(Some(profile)) => profile,
                    Ok(None) => return tool_error_with_sql(&sql, None, CONNECTION_NOT_FOUND),
                    Err(err) => return tool_error_with_sql(&sql, None, err.to_string()),
                };
                let dialect = profile.kind.dialect();
                let Some(session_id) = find_open_session_for_profile(app, profile_id).await else {
                    return tool_error_with_sql(&sql, Some(profile.name), NO_OPEN_SESSION);
                };
                (session_id, None, true, Some(profile.name), dialect)
            }
        };

    if !mcp.has_ui_sink() {
        return tool_error_with_sql(&sql, connection_name, UI_NOT_READY);
    }

    let (classification, dangers) = classify_query(&sql, dialect);
    let proposal = McpProposal {
        id: Uuid::new_v4(),
        tab_id: target_tab_id,
        session_id: target_session_id,
        open_new_tab,
        title,
        explanation,
        sql: sql.clone(),
        classification: classification.to_string(),
        dangers,
        created_at: now_millis(),
    };
    let proposal_id = proposal.id;
    mcp.emit(McpUiEvent::Proposal { proposal });
    ToolCallOutput::ok_json(&json!({
        "proposalId": proposal_id,
        "delivered": true,
        "note": PROPOSE_NOTE
    }))
    .with_connection(connection_name)
    .with_sql(Some(sql))
}

// ---------------------------------------------------------------------------
// Read-only query output shape and size cap
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpQueryOutput {
    pub(crate) elapsed_ms: f64,
    pub(crate) statements: Vec<McpStatementOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output_truncated: Option<bool>,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum McpStatementOutput {
    Rows {
        columns: Vec<McpColumn>,
        rows: Vec<Vec<Option<String>>>,
        row_count: u64,
        has_more: bool,
        truncated_cells: Vec<[u32; 2]>,
    },
    Command {
        tag: String,
        rows_affected: Option<u64>,
    },
}

#[derive(Debug, Serialize)]
pub(crate) struct McpColumn {
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) data_type: Option<String>,
}

impl McpQueryOutput {
    pub(crate) fn from_outcome(outcome: QueryOutcome) -> Self {
        let statements = outcome
            .results
            .into_iter()
            .map(|result| match result {
                StatementResult::Rows { result, .. } => McpStatementOutput::Rows {
                    columns: result
                        .columns
                        .into_iter()
                        .map(|column| McpColumn {
                            name: column.name,
                            data_type: column.type_name,
                        })
                        .collect(),
                    rows: result.rows,
                    row_count: result.row_count,
                    has_more: result.has_more,
                    truncated_cells: result.truncated_cells,
                },
                StatementResult::Command {
                    tag, rows_affected, ..
                } => McpStatementOutput::Command { tag, rows_affected },
            })
            .collect();
        Self {
            elapsed_ms: outcome.elapsed_ms,
            statements,
            output_truncated: None,
        }
    }
}

fn serialized_len(output: &McpQueryOutput) -> usize {
    serde_json::to_string(output)
        .map(|text| text.len())
        .unwrap_or(0)
}

/// Enforce the serialized text cap by dropping trailing rows and setting
/// `outputTruncated`. Returns `true` when anything was dropped.
pub(crate) fn cap_output_size(output: &mut McpQueryOutput, max_bytes: usize) -> bool {
    let mut size = serialized_len(output);
    if size <= max_bytes {
        return false;
    }
    output.output_truncated = Some(true);
    loop {
        if size <= max_bytes {
            break;
        }
        let total_rows: usize = output
            .statements
            .iter()
            .map(|statement| match statement {
                McpStatementOutput::Rows { rows, .. } => rows.len(),
                McpStatementOutput::Command { .. } => 0,
            })
            .sum();
        if total_rows == 0 {
            break;
        }
        let excess = size - max_bytes;
        let drop_estimate = (excess as u128 * total_rows as u128).div_ceil(size as u128) as usize;
        let drop_estimate = drop_estimate.max(1);
        let Some(statement) = output.statements.iter_mut().rev().find(|statement| {
            matches!(statement, McpStatementOutput::Rows { rows, .. } if !rows.is_empty())
        }) else {
            break;
        };
        if let McpStatementOutput::Rows {
            rows,
            row_count,
            has_more,
            ..
        } = statement
        {
            let drop_count = drop_estimate.min(rows.len());
            rows.truncate(rows.len() - drop_count);
            *row_count = rows.len() as u64;
            *has_more = true;
        }
        size = serialized_len(output);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    use db_core::{ResultColumn, ResultSet};
    use serde_json::Value;

    use crate::dto::PasswordUpdate;
    use crate::mcp::McpUiSink;
    use crate::service;
    use crate::test_support::{Fixture, fixture, test_profile};

    struct CaptureSink {
        events: StdMutex<Vec<McpUiEvent>>,
    }

    impl CaptureSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: StdMutex::new(Vec::new()),
            })
        }

        fn events(&self) -> Vec<McpUiEvent> {
            self.events.lock().unwrap().clone()
        }
    }

    impl McpUiSink for CaptureSink {
        fn emit(&self, event: McpUiEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    async fn exposed_profile(fx: &Fixture, name: &str, read_only: bool) -> ConnectionProfile {
        let mut profile = test_profile(Uuid::new_v4(), name);
        profile.read_only = read_only;
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            profile,
            PasswordUpdate::Set { value: "pw".into() },
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        fx.mcp.set_profile_exposed(saved.id, true).await.unwrap();
        saved
    }

    fn rows_outcome(rows: Vec<Vec<Option<String>>>) -> QueryOutcome {
        QueryOutcome {
            results: vec![StatementResult::Rows {
                statement_index: 0,
                result: ResultSet {
                    columns: vec![ResultColumn {
                        name: "c".into(),
                        type_name: Some("text".into()),
                    }],
                    row_count: rows.len() as u64,
                    rows,
                    truncated_cells: Vec::new(),
                    has_more: false,
                },
            }],
            elapsed_ms: 1.5,
        }
    }

    fn parse_tool_json(output: &ToolCallOutput) -> Value {
        serde_json::from_str(&output.text).unwrap()
    }

    #[tokio::test]
    async fn list_connections_only_returns_exposed_without_secrets() {
        let fx = fixture();
        let exposed = exposed_profile(&fx, "exposed", false).await;
        let hidden = service::profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "hidden"),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();

        let output = call_tool(&fx.state, &fx.mcp, "list_connections", &json!({})).await;
        assert!(!output.is_error, "{}", output.text);
        let list: Value = parse_tool_json(&output);
        let array = list.as_array().unwrap();
        assert_eq!(array.len(), 1);
        assert_eq!(array[0]["id"], exposed.id.to_string());
        assert_eq!(array[0]["name"], "exposed");
        assert_eq!(array[0]["kind"], "postgres");
        assert_eq!(array[0]["database"], "postgres");
        assert_eq!(array[0]["openInApp"], false);
        assert!(array[0].get("host").is_none());
        assert!(array[0].get("username").is_none());
        assert!(array[0].get("password").is_none());
        assert_ne!(exposed.id, hidden.id);

        let _session = service::session_connect(&fx.state, exposed.id)
            .await
            .unwrap();
        let output = call_tool(&fx.state, &fx.mcp, "list_connections", &json!({})).await;
        let list = parse_tool_json(&output);
        assert_eq!(list[0]["openInApp"], true);
    }

    #[tokio::test]
    async fn non_exposed_and_unknown_profiles_get_generic_error() {
        let fx = fixture();
        let hidden = service::profile_save(
            &fx.state,
            &fx.mcp,
            test_profile(Uuid::new_v4(), "hidden"),
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        let unknown = Uuid::new_v4();

        for connection in [hidden.id, unknown] {
            for (tool, args) in [
                (
                    "list_schemas",
                    json!({ "connectionId": connection.to_string() }),
                ),
                (
                    "list_tables",
                    json!({ "connectionId": connection.to_string(), "schema": "public" }),
                ),
                (
                    "describe_table",
                    json!({ "connectionId": connection.to_string(), "schema": "public", "table": "t" }),
                ),
                (
                    "run_readonly_query",
                    json!({ "connectionId": connection.to_string(), "sql": "SELECT 1" }),
                ),
            ] {
                let output = call_tool(&fx.state, &fx.mcp, tool, &args).await;
                assert!(output.is_error);
                assert_eq!(output.text, CONNECTION_NOT_FOUND);
            }
        }
        assert_eq!(
            fx.shared
                .connect_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test]
    async fn run_readonly_query_rejects_delete_before_touching_session() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "rw", false).await;

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": profile.id.to_string(), "sql": "DELETE FROM t" }),
        )
        .await;
        assert!(output.is_error);
        let expected_reason =
            match check_read_only_with("DELETE FROM t", db_core::SqlDialect::Postgres).unwrap_err()
            {
                DbError::ReadOnlyViolation { reason, .. } => reason,
                other => panic!("unexpected guard error: {other:?}"),
            };
        assert_eq!(
            output.text,
            format!(
                "Rejected: statement 0 is not read-only ({expected_reason}). Nullpunkt only executes read-only SQL for MCP clients. Use propose_query to hand this statement to the user, who can review and run it in Nullpunkt."
            )
        );
        assert_eq!(
            fx.shared
                .connect_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(fx.shared.query_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_readonly_query_uses_forced_readonly_session_with_limits() {
        let fx = fixture();
        let mut profile = test_profile(Uuid::new_v4(), "rw");
        profile.read_only = false;
        profile.statement_timeout_ms = 120_000;
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            profile,
            PasswordUpdate::Set {
                value: "secret-pw".into(),
            },
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        fx.mcp.set_profile_exposed(saved.id, true).await.unwrap();
        *fx.shared.query_outcome.lock().unwrap() =
            Some(rows_outcome(vec![vec![Some("one".into())], vec![None]]));

        let args = json!({
            "connectionId": saved.id.to_string(),
            "sql": "SELECT c FROM t",
            "maxRows": 5
        });
        let output = call_tool(&fx.state, &fx.mcp, "run_readonly_query", &args).await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(output.connection_name.as_deref(), Some("rw"));
        assert_eq!(output.sql.as_deref(), Some("SELECT c FROM t"));

        {
            let profiles_seen = fx.shared.profiles_seen.lock().unwrap();
            assert_eq!(profiles_seen.len(), 1);
            let seen = &profiles_seen[0];
            assert!(seen.read_only, "MCP session must be forced read-only");
            assert_eq!(seen.statement_timeout_ms, 60_000);
            assert_eq!(seen.access_mode(), db_core::AccessMode::ReadOnly);
        }
        assert_eq!(
            fx.shared.last_password(),
            Some(Some("secret-pw".to_string()))
        );

        {
            let calls = fx.shared.query_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert!(!calls[0].0.confirmed_dangerous);
            assert_eq!(calls[0].0.max_rows, Some(5));
            assert_eq!(calls[0].1.max_rows, 5);
            assert_eq!(calls[0].1.max_cell_chars, 2000);
        }

        let result = parse_tool_json(&output);
        assert_eq!(result["elapsedMs"], 1.5);
        let statement = &result["statements"][0];
        assert_eq!(statement["type"], "rows");
        assert_eq!(statement["columns"][0]["name"], "c");
        assert_eq!(statement["columns"][0]["type"], "text");
        assert_eq!(statement["rows"][0][0], "one");
        assert!(statement["rows"][1][0].is_null());
        assert_eq!(statement["rowCount"], 2);
        assert_eq!(statement["hasMore"], false);
        assert_eq!(statement["truncatedCells"], json!([]));
        assert!(result.get("outputTruncated").is_none());

        // Cached session is reused for the next call.
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": saved.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(
            fx.shared
                .connect_count
                .load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let calls = fx.shared.query_calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].0.max_rows, Some(100));
        assert_eq!(calls[1].1.max_rows, 100);
    }

    #[tokio::test]
    async fn run_readonly_query_passes_ssh_secret_only_when_tunnel_enabled() {
        let fx = fixture();
        let mut profile = test_profile(Uuid::new_v4(), "tunneled");
        profile.ssh_tunnel = Some(db_core::SshTunnelConfig {
            enabled: true,
            host: "jump.example".into(),
            port: 22,
            username: "jump".into(),
            auth: db_core::SshAuthMethod::Password,
        });
        let saved = service::profile_save(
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
        fx.mcp.set_profile_exposed(saved.id, true).await.unwrap();

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": saved.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(fx.shared.last_ssh_secret(), Some(Some("ssh-pw".into())));
        assert_eq!(fx.shared.last_credential_presence(), Some((true, true)));

        // Disabling the tunnel keeps the stored secret but does not pass it.
        let mut disabled = saved.clone();
        disabled.ssh_tunnel = Some(db_core::SshTunnelConfig {
            enabled: false,
            host: "jump.example".into(),
            port: 22,
            username: "jump".into(),
            auth: db_core::SshAuthMethod::Password,
        });
        service::profile_save(
            &fx.state,
            &fx.mcp,
            disabled,
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": saved.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(fx.shared.last_ssh_secret(), Some(None));
        assert_eq!(fx.shared.last_credential_presence(), Some((true, false)));
    }

    #[tokio::test]
    async fn run_readonly_query_zero_timeout_is_capped_and_connection_errors_drop_session() {
        let fx = fixture();
        let mut profile = test_profile(Uuid::new_v4(), "zero");
        profile.read_only = true;
        profile.statement_timeout_ms = 0;
        let saved = service::profile_save(
            &fx.state,
            &fx.mcp,
            profile,
            PasswordUpdate::Keep,
            PasswordUpdate::Keep,
        )
        .await
        .unwrap();
        fx.mcp.set_profile_exposed(saved.id, true).await.unwrap();

        *fx.shared.query_error.lock().unwrap() = Some(DbError::Connection("gone".into()));
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": saved.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(output.is_error);
        let seen = fx.shared.profiles_seen.lock().unwrap()[0].clone();
        assert_eq!(seen.statement_timeout_ms, 60_000);
        // The broken session was dropped so the next call reconnects.
        assert!(!fx.mcp.has_cached_session(saved.id).await);

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": saved.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert_eq!(
            fx.shared
                .connect_count
                .load(std::sync::atomic::Ordering::SeqCst),
            2
        );
    }

    #[tokio::test]
    async fn run_readonly_query_output_is_capped_at_512kib() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "big", true).await;
        let cell = "x".repeat(2000);
        let rows: Vec<Vec<Option<String>>> = (0..400).map(|_| vec![Some(cell.clone())]).collect();
        assert!(rows.len() * cell.len() > MAX_OUTPUT_BYTES);
        *fx.shared.query_outcome.lock().unwrap() = Some(rows_outcome(rows));

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": profile.id.to_string(), "sql": "SELECT c FROM big", "maxRows": 1000 }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert!(output.text.len() <= MAX_OUTPUT_BYTES);
        let result = parse_tool_json(&output);
        assert_eq!(result["outputTruncated"], true);
        let rows = result["statements"][0]["rows"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert!(rows.len() < 400);
        assert_eq!(result["statements"][0]["rowCount"], rows.len() as u64);
        assert_eq!(result["statements"][0]["hasMore"], true);
    }

    #[tokio::test]
    async fn cap_output_size_drops_trailing_rows_and_flags_truncation() {
        let mut output = McpQueryOutput::from_outcome(rows_outcome(vec![
            vec![Some("aaaa".into())],
            vec![Some("bbbb".into())],
            vec![Some("cccc".into())],
        ]));
        let full = serialized_len(&output);
        assert!(!cap_output_size(&mut output, full));
        assert!(output.output_truncated.is_none());

        assert!(cap_output_size(&mut output, full - 10));
        let result = serde_json::to_value(&output).unwrap();
        assert_eq!(result["outputTruncated"], true);
        assert!(result["statements"][0]["rows"].as_array().unwrap().len() < 3);
    }

    #[tokio::test]
    async fn propose_query_classifies_emits_and_never_executes() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "rw", false).await;
        let session = service::session_connect(&fx.state, profile.id)
            .await
            .unwrap();
        let sink = CaptureSink::new();
        fx.mcp.subscribe(sink.clone());

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "propose_query",
            &json!({
                "connectionId": profile.id.to_string(),
                "sql": "SELECT 1",
                "title": "Read one",
                "explanation": "harmless"
            }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        let result = parse_tool_json(&output);
        assert_eq!(result["delivered"], true);
        assert_eq!(
            result["note"],
            "The query was shown to the user in Nullpunkt. It has NOT been executed."
        );
        assert!(result["proposalId"].as_str().is_some());

        let events = sink.events();
        let proposal_count = events
            .iter()
            .filter(|event| matches!(event, McpUiEvent::Proposal { .. }))
            .count();
        assert_eq!(proposal_count, 1);
        let Some(McpUiEvent::Proposal { proposal }) = events
            .iter()
            .find(|event| matches!(event, McpUiEvent::Proposal { .. }))
        else {
            panic!("expected proposal event");
        };
        assert_eq!(proposal.tab_id, None);
        assert_eq!(proposal.session_id, session.session_id);
        assert!(proposal.open_new_tab);
        assert_eq!(proposal.title.as_deref(), Some("Read one"));
        assert_eq!(proposal.explanation.as_deref(), Some("harmless"));
        assert_eq!(proposal.classification, "read");
        assert!(proposal.dangers.is_empty());
        assert!(proposal.created_at > 0);
        assert!(proposal.created_at <= now_millis());

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "propose_query",
            &json!({
                "connectionId": profile.id.to_string(),
                "sql": "DROP TABLE important"
            }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        let events = sink.events();
        let last = events
            .iter()
            .rev()
            .find_map(|event| match event {
                McpUiEvent::Proposal { proposal } => Some(proposal),
                _ => None,
            })
            .unwrap();
        assert_eq!(last.classification, "write");
        assert_eq!(last.dangers.len(), 1);
        assert_eq!(last.dangers[0].kind, db_core::DangerKind::Drop);
        assert_eq!(last.dangers[0].statement_index, 0);

        // Neither proposal executed any SQL.
        assert!(fx.shared.query_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn propose_query_tab_path_and_error_cases() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "tabbed", true).await;
        let session = service::session_connect(&fx.state, profile.id)
            .await
            .unwrap();
        let sink = CaptureSink::new();
        fx.mcp.subscribe(sink.clone());

        fx.mcp.sync_tabs(vec![crate::dto::McpTabSnapshot {
            tab_id: "tab-1".into(),
            session_id: session.session_id,
            title: "Query 1".into(),
            sql: "SELECT 1".into(),
        }]);

        // list_editor_tabs / get_editor_sql
        let tabs = call_tool(&fx.state, &fx.mcp, "list_editor_tabs", &json!({})).await;
        assert!(!tabs.is_error, "{}", tabs.text);
        let tabs: Value = parse_tool_json(&tabs);
        assert_eq!(tabs.as_array().unwrap().len(), 1);
        assert_eq!(tabs[0]["tabId"], "tab-1");
        assert_eq!(tabs[0]["connectionId"], profile.id.to_string());
        assert_eq!(tabs[0]["connectionName"], "tabbed");
        assert_eq!(tabs[0]["sqlLength"], 8);

        let sql = call_tool(
            &fx.state,
            &fx.mcp,
            "get_editor_sql",
            &json!({ "tabId": "tab-1" }),
        )
        .await;
        assert!(!sql.is_error, "{}", sql.text);
        let sql: Value = parse_tool_json(&sql);
        assert_eq!(sql["sql"], "SELECT 1");
        assert_eq!(sql["tabId"], "tab-1");

        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "propose_query",
            &json!({ "tabId": "tab-1", "sql": "DELETE FROM t" }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        let events = sink.events();
        let Some(McpUiEvent::Proposal { proposal }) = events
            .iter()
            .rev()
            .find(|event| matches!(event, McpUiEvent::Proposal { .. }))
        else {
            panic!("expected proposal");
        };
        assert_eq!(proposal.tab_id.as_deref(), Some("tab-1"));
        assert_eq!(proposal.session_id, session.session_id);
        assert!(!proposal.open_new_tab);
        assert_eq!(proposal.classification, "write");
        assert_eq!(proposal.dangers.len(), 1);
        assert_eq!(
            proposal.dangers[0].kind,
            db_core::DangerKind::DeleteWithoutWhere
        );

        // Validation and targeting errors.
        for (args, expected) in [
            (
                json!({ "sql": "SELECT 1" }),
                "Invalid arguments: provide either `tabId` or `connectionId`",
            ),
            (
                json!({ "sql": "SELECT 1", "tabId": "tab-1", "connectionId": profile.id.to_string() }),
                "Invalid arguments: provide exactly one of `tabId` or `connectionId`",
            ),
            (
                json!({ "sql": "   ", "tabId": "tab-1" }),
                "Invalid arguments: `sql` must not be empty",
            ),
            (
                json!({ "sql": "SELECT 1", "tabId": "missing" }),
                "Tab not found or not enabled for MCP",
            ),
            (
                json!({ "sql": "SELECT 1", "connectionId": Uuid::new_v4().to_string() }),
                CONNECTION_NOT_FOUND,
            ),
        ] {
            let output = call_tool(&fx.state, &fx.mcp, "propose_query", &args).await;
            assert!(output.is_error);
            assert_eq!(output.text, expected);
        }

        let long_title = "x".repeat(PROPOSE_MAX_TITLE_CHARS + 1);
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "propose_query",
            &json!({ "sql": "SELECT 1", "tabId": "tab-1", "title": long_title }),
        )
        .await;
        assert!(output.is_error);

        // Unexposed profile: the tab and connection disappear from MCP.
        fx.mcp.set_profile_exposed(profile.id, false).await.unwrap();
        let tabs = call_tool(&fx.state, &fx.mcp, "list_editor_tabs", &json!({})).await;
        let tabs: Value = parse_tool_json(&tabs);
        assert!(tabs.as_array().unwrap().is_empty());
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "get_editor_sql",
            &json!({ "tabId": "tab-1" }),
        )
        .await;
        assert!(output.is_error);
    }

    #[tokio::test]
    async fn propose_query_requires_open_session_for_connection_and_ui_sink() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "nosession", true).await;

        // No UI subscribed yet -> UI not ready (checked after target resolves).
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "propose_query",
            &json!({ "connectionId": profile.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(output.is_error);
        assert_eq!(
            output.text,
            "No open Nullpunkt session for this connection. Ask the user to connect to it in Nullpunkt first."
        );

        let sink = CaptureSink::new();
        fx.mcp.subscribe(sink);
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "propose_query",
            &json!({ "connectionId": profile.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(output.is_error);
        assert_eq!(
            output.text,
            "No open Nullpunkt session for this connection. Ask the user to connect to it in Nullpunkt first."
        );

        // With an open session but without any sink, the UI error is returned.
        let fx2 = fixture();
        let profile2 = exposed_profile(&fx2, "nosink", true).await;
        service::session_connect(&fx2.state, profile2.id)
            .await
            .unwrap();
        let output = call_tool(
            &fx2.state,
            &fx2.mcp,
            "propose_query",
            &json!({ "connectionId": profile2.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(output.is_error);
        assert_eq!(output.text, "Nullpunkt UI is not ready");
    }

    #[tokio::test]
    async fn profile_delete_removes_exposure_and_drops_mcp_session() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "doomed", true).await;
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({ "connectionId": profile.id.to_string(), "sql": "SELECT 1" }),
        )
        .await;
        assert!(!output.is_error, "{}", output.text);
        assert!(fx.mcp.has_cached_session(profile.id).await);

        service::profile_delete(&fx.state, &fx.mcp, profile.id)
            .await
            .unwrap();
        assert!(!fx.mcp.has_cached_session(profile.id).await);
        assert!(!fx.mcp.exposed_profile_ids().contains(&profile.id));
        assert!(*fx.shared.disconnect_count.lock().unwrap() >= 1);
        let reloaded =
            super::super::settings::McpSettingsStore::load(fx.dir.path().join("mcp.json")).unwrap();
        assert!(
            !reloaded
                .get()
                .unwrap()
                .exposed_profile_ids
                .contains(&profile.id)
        );
    }

    #[tokio::test]
    async fn list_schemas_tables_and_describe_table_work_over_mcp_session() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "catalog", true).await;
        let connection = profile.id.to_string();

        let schemas = call_tool(
            &fx.state,
            &fx.mcp,
            "list_schemas",
            &json!({ "connectionId": connection }),
        )
        .await;
        assert!(!schemas.is_error, "{}", schemas.text);
        let schemas: Value = parse_tool_json(&schemas);
        assert_eq!(schemas.as_array().unwrap().len(), 1);
        assert_eq!(schemas[0]["name"], "public");

        let schemas = call_tool(
            &fx.state,
            &fx.mcp,
            "list_schemas",
            &json!({ "connectionId": connection, "includeSystem": true }),
        )
        .await;
        let schemas: Value = parse_tool_json(&schemas);
        assert_eq!(schemas.as_array().unwrap().len(), 2);

        let tables = call_tool(
            &fx.state,
            &fx.mcp,
            "list_tables",
            &json!({ "connectionId": connection, "schema": "public" }),
        )
        .await;
        assert!(!tables.is_error, "{}", tables.text);
        let tables: Value = parse_tool_json(&tables);
        assert_eq!(tables[0]["name"], "users");

        let schema = call_tool(
            &fx.state,
            &fx.mcp,
            "describe_table",
            &json!({ "connectionId": connection, "schema": "public", "table": "users" }),
        )
        .await;
        assert!(!schema.is_error, "{}", schema.text);
        let schema: Value = parse_tool_json(&schema);
        assert_eq!(schema["primaryKey"][0], "id");
        assert_eq!(schema["columns"][0]["name"], "id");
    }

    #[tokio::test]
    async fn run_readonly_query_invalid_delete_in_second_statement_is_rejected() {
        let fx = fixture();
        let profile = exposed_profile(&fx, "script", true).await;
        let output = call_tool(
            &fx.state,
            &fx.mcp,
            "run_readonly_query",
            &json!({
                "connectionId": profile.id.to_string(),
                "sql": "SELECT 1; DROP TABLE x"
            }),
        )
        .await;
        assert!(output.is_error);
        assert!(
            output
                .text
                .starts_with("Rejected: statement 1 is not read-only")
        );
        assert_eq!(
            fx.shared
                .connect_count
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }
}
