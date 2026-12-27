//! DTOs that exist only at the UI boundary (commands / events of the desktop
//! app). All db-core DTOs are passed through unchanged.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use db_core::{AccessMode, DbKind, ServerInfo};

/// Info about one database kind known to the build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbKindInfo {
    pub kind: DbKind,
    /// Short badge shown in the UI (`PG`, `MY`, `SQ`, `MS`).
    pub badge: String,
    /// Whether a driver for this kind is compiled into this build.
    pub available: bool,
    /// Conventional TCP port; `null` for file-based engines.
    pub default_port: Option<u16>,
}

/// App version and the database kinds this build knows about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub version: String,
    /// Every kind in `DbKind::ALL` order; see `available` on each entry.
    pub available_kinds: Vec<DbKindInfo>,
}

/// What `profile_save` should do with a stored secret (the database password
/// or the SSH tunnel secret).
///
/// Wire format (internally tagged):
/// `{ "action": "keep" } | { "action": "set", "value": "..." } | { "action": "clear" }`.
///
/// Deliberately not `Clone`, not `Serialize` and `Debug` redacts the value so a
/// secret can never be echoed back, logged or copied by accident.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum PasswordUpdate {
    /// Leave the stored secret untouched.
    Keep,
    /// Replace the stored secret; moved into a `SecretString` immediately.
    Set { value: String },
    /// Delete the stored secret.
    Clear,
}

impl fmt::Debug for PasswordUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PasswordUpdate::Keep => f.write_str("PasswordUpdate::Keep"),
            PasswordUpdate::Set { .. } => f.write_str("PasswordUpdate::Set(<redacted>)"),
            PasswordUpdate::Clear => f.write_str("PasswordUpdate::Clear"),
        }
    }
}

/// An open session, as returned by `session_connect`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub session_id: Uuid,
    pub profile_id: Uuid,
    pub profile_name: String,
    pub kind: DbKind,
    pub access_mode: AccessMode,
    pub server_info: ServerInfo,
}

/// Lightweight session entry for `sessions_list` (no server round-trip).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub session_id: Uuid,
    pub profile_id: Uuid,
    pub profile_name: String,
    pub kind: DbKind,
    pub access_mode: AccessMode,
}

/// Result of `query_export` when the user picked a destination file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    pub path: String,
    pub rows: u64,
}

/// Status of the MCP integration, shown in the Settings → MCP panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatus {
    pub enabled: bool,
    pub listening: bool,
    pub clients_connected: u32,
    pub exposed_profile_ids: Vec<Uuid>,
    /// Absolute path of the running Nullpunkt executable.
    pub command: String,
    pub args: Vec<String>,
    /// Ready-to-paste JSON snippet for Claude Desktop's config file (same as the
    /// `claude-desktop` entry in [`McpStatus::client_setups`]).
    pub config_snippet: String,
    /// Per-client setup instructions (Claude Code, Codex, Grok Build, OpenCode,
    /// Claude Desktop).
    pub client_setups: Vec<McpClientSetup>,
    /// Set when the endpoint could not be started (bind/write failure).
    pub error: Option<String>,
}

/// How to register Nullpunkt as an MCP server with one MCP client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpClientSetup {
    /// Stable client id (`claude-code`, `codex`, `grok-build`, `opencode`,
    /// `claude-desktop`).
    pub id: String,
    /// Display name shown in the client selector.
    pub name: String,
    /// One-line instruction (where to run the command or which file to edit).
    pub hint: String,
    /// Command or configuration text to copy.
    pub snippet: String,
}

/// One SQL proposal handed from an MCP client to the user's Nullpunkt window.
///
/// Proposals are never executed by the backend; the user reviews and runs them
/// through the normal guarded query path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpProposal {
    pub id: Uuid,
    pub tab_id: Option<String>,
    pub session_id: Uuid,
    pub open_new_tab: bool,
    pub title: Option<String>,
    pub explanation: Option<String>,
    pub sql: String,
    /// `"read"`, `"write"` or `"other"`.
    pub classification: String,
    pub dangers: Vec<db_core::Danger>,
    pub created_at: u64,
}

/// One MCP tool invocation in the UI-only audit list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpActivity {
    pub id: u64,
    pub at: u64,
    pub tool: String,
    pub connection_name: Option<String>,
    pub sql: Option<String>,
    pub ok: bool,
    pub message: Option<String>,
}

/// Event pushed from the backend to the MCP settings UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum McpUiEvent {
    Proposal { proposal: McpProposal },
    Activity { entry: McpActivity },
    Status { status: McpStatus },
}

/// Mirror of one GUI SQL tab sent to the backend for MCP tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTabSnapshot {
    pub tab_id: String,
    pub session_id: Uuid,
    pub title: String,
    pub sql: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_event_wire_shape_uses_camel_case_job_id() {
        let started = BackupEvent::Started {
            job_id: Uuid::nil(),
        };
        let json = serde_json::to_value(&started).unwrap();
        assert_eq!(json["type"], "started");
        assert_eq!(json["jobId"], Uuid::nil().to_string());
        assert!(json.get("job_id").is_none());

        let log = BackupEvent::Log {
            line: "pg_dump: reading schemas".into(),
        };
        let json = serde_json::to_value(&log).unwrap();
        assert_eq!(json["type"], "log");
        assert_eq!(json["line"], "pg_dump: reading schemas");

        let finished = BackupEvent::Finished;
        let json = serde_json::to_value(&finished).unwrap();
        assert_eq!(json["type"], "finished");

        // Round-trip through serde for all variants.
        for event in [started, log, finished] {
            let text = serde_json::to_string(&event).unwrap();
            let back: BackupEvent = serde_json::from_str(&text).unwrap();
            assert_eq!(back, event);
        }
    }
}

// ---------------------------------------------------------------------------
// Backup & restore
// ---------------------------------------------------------------------------

/// Backup/restore format. Backups are limited to `Custom` (`pg_dump
/// --format=c`) and `Plain` (`pg_dump --format=p`); `Tar` (`pg_dump --format=t`)
/// and `Directory` (`pg_dump --format=d`) are restore-only inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackupFormat {
    /// PostgreSQL custom format (`PGDMP` magic, restored with `pg_restore`).
    Custom,
    /// Plain SQL text (restored with `psql`).
    Plain,
    /// pg_dump tar format (a tar archive whose first entry is `toc.dat`,
    /// restored with `pg_restore --format=t`).
    Tar,
    /// pg_dump directory format (a folder containing `toc.dat`, restored with
    /// `pg_restore --format=d`).
    Directory,
}

/// What a backup includes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackupContent {
    /// Schema and data.
    #[default]
    All,
    /// Schema only (`--schema-only`).
    SchemaOnly,
    /// Data only (`--data-only`).
    DataOnly,
}

/// One discovered external PostgreSQL tool.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub path: String,
    pub version: Option<String>,
}

/// Result of `backup_tools_status` (and the pick/reset commands).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupToolsStatus {
    /// User-configured tools directory, if any.
    pub tools_dir: Option<String>,
    pub pg_dump: Option<ToolInfo>,
    pub pg_restore: Option<ToolInfo>,
    pub psql: Option<ToolInfo>,
}

/// A file chosen through a native dialog from Rust. The frontend only ever
/// receives the one-time `token`; the path stays in the backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedFile {
    pub token: Uuid,
    pub file_name: String,
    pub format: BackupFormat,
    pub size_bytes: Option<u64>,
    /// True when the file is gzip-compressed: for restore sources it is
    /// decompressed while streaming into the tool's stdin; for save tokens it
    /// records that the backup will be written as gzip output (plain SQL with
    /// a compression level > 0). Always false for directory-format sources.
    pub compressed: bool,
}

/// Options for `backup_create` (`pg_dump`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupOptions {
    pub format: BackupFormat,
    /// Schemas to dump; empty means all schemas.
    #[serde(default)]
    pub schemas: Vec<String>,
    #[serde(default)]
    pub content: BackupContent,
    #[serde(default)]
    pub no_owner: bool,
    #[serde(default)]
    pub no_privileges: bool,
    /// Compression level passed as `--compress=N` (0-9). `None` uses pg_dump's
    /// default. For plain format, `Some(n)` with `n > 0` produces a gzip
    /// `.sql.gz` file; custom format is always compressed internally.
    #[serde(default)]
    pub compression: Option<u8>,
}

/// Options for `backup_restore`. `clean` and `no_owner` only apply to the
/// `pg_restore` formats (custom, tar, directory) and are ignored for plain SQL
/// (`psql`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreOptions {
    #[serde(default)]
    pub clean: bool,
    #[serde(default)]
    pub no_owner: bool,
    #[serde(default)]
    pub single_transaction: bool,
    #[serde(default)]
    pub exit_on_error: bool,
}

/// Event streamed from the backend during a backup/restore job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum BackupEvent {
    /// First event: the job id can be passed to `backup_cancel`.
    Started {
        #[serde(rename = "jobId")]
        job_id: Uuid,
    },
    /// One line of tool output (stdout/stderr).
    Log { line: String },
    /// Last event, emitted before the command resolves or rejects.
    Finished,
}

/// Result of `backup_create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupResult {
    pub path: String,
    pub bytes: u64,
    pub duration_ms: u64,
    pub warnings: Vec<String>,
}

/// Result of `backup_restore`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreResult {
    pub path: String,
    pub duration_ms: u64,
    pub warnings: Vec<String>,
}
