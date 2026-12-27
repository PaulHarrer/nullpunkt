//! PostgreSQL backup & restore dialog state and pure helpers.
//!
//! Ports `src/lib/backup.ts` and the state machine of
//! `src/components/backup/BackupDialog.tsx`. Jobs run through the
//! `app_core::backup` service; progress events stream over a
//! [`BackupEventSink`] bridge that wakes the Rune UI (the same pattern as
//! `McpBridge`), and the final result arrives through a `Latest` slot.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use app_core::backup::{self as core_backup, BackupEventSink};
use app_core::dto::{
    BackupContent, BackupEvent, BackupFormat, BackupOptions, BackupResult, BackupToolsStatus,
    PickedFile, RestoreOptions, RestoreResult, ToolInfo,
};
use app_core::error::CommandError;
use rune::{Latest, Tx, Waker};
use rune_kit::SelectState;
use uuid::Uuid;

use crate::bridge;
use crate::manager::DisplayError;
use crate::state::{AppState, DialogId};

/// Whether backup/restore is implemented for `kind`.
///
/// Only PostgreSQL profiles are supported for now; other engines (including
/// MySQL/MariaDB) hide the backup/restore actions.
pub fn backup_supported(kind: db_core::DbKind) -> bool {
    matches!(kind, db_core::DbKind::Postgres)
}

/// Client-side cap for the live job log (oldest lines are dropped).
pub const BACKUP_LOG_LIMIT: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupDialogTab {
    Backup,
    Restore,
}

impl BackupDialogTab {
    pub fn label(self) -> &'static str {
        match self {
            BackupDialogTab::Backup => t!("backup.tab.backup"),
            BackupDialogTab::Restore => t!("backup.tab.restore"),
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            BackupDialogTab::Backup => "backup",
            BackupDialogTab::Restore => "restore",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackupToolName {
    PgDump,
    PgRestore,
    Psql,
}

impl BackupToolName {
    pub const ALL: [BackupToolName; 3] = [
        BackupToolName::PgDump,
        BackupToolName::PgRestore,
        BackupToolName::Psql,
    ];

    pub fn label(self) -> &'static str {
        match self {
            BackupToolName::PgDump => "pg_dump",
            BackupToolName::PgRestore => "pg_restore",
            BackupToolName::Psql => "psql",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            BackupToolName::PgDump => "pg_dump",
            BackupToolName::PgRestore => "pg_restore",
            BackupToolName::Psql => "psql",
        }
    }

    pub fn info(self, status: &BackupToolsStatus) -> Option<&ToolInfo> {
        match self {
            BackupToolName::PgDump => status.pg_dump.as_ref(),
            BackupToolName::PgRestore => status.pg_restore.as_ref(),
            BackupToolName::Psql => status.psql.as_ref(),
        }
    }
}

pub fn backup_format_label(format: BackupFormat) -> &'static str {
    match format {
        BackupFormat::Custom => t!("backup.format.custom"),
        BackupFormat::Plain => t!("backup.format.plain"),
        BackupFormat::Tar => t!("backup.format.tar"),
        BackupFormat::Directory => t!("backup.format.directory"),
    }
}

pub fn backup_content_label(content: BackupContent) -> &'static str {
    match content {
        BackupContent::All => t!("backup.content.all"),
        BackupContent::SchemaOnly => t!("backup.content.schema_only"),
        BackupContent::DataOnly => t!("backup.content.data_only"),
    }
}

/// `--compress=N` choices; `None` leaves pg_dump's default.
/// The labels here are English; views show [`compression_label`].
pub const BACKUP_COMPRESSION_OPTIONS: &[(Option<u8>, &str)] = &[
    (None, "Default (pg_dump)"),
    (Some(0), "None (0)"),
    (Some(1), "Fast (1)"),
    (Some(6), "Balanced (6)"),
    (Some(9), "Maximum (9)"),
];

/// Options offered for gzip-compressed plain SQL (positive levels only).
pub const PLAIN_GZIP_LEVEL_OPTIONS: &[(u8, &str)] =
    &[(1, "Fast (1)"), (6, "Balanced (6)"), (9, "Maximum (9)")];

/// The display name of a compression choice from the option lists above.
pub fn compression_label(level: Option<u8>) -> &'static str {
    match level {
        None => t!("backup.compression.default"),
        Some(0) => t!("backup.compression.none"),
        Some(1) => t!("backup.compression.fast"),
        Some(6) => t!("backup.compression.balanced"),
        Some(_) => t!("backup.compression.maximum"),
    }
}

/// True when plain SQL format will be written as a gzip `.sql.gz` file.
pub fn is_gzip_backup(format: BackupFormat, compression: Option<u8>) -> bool {
    format == BackupFormat::Plain && compression.is_some_and(|level| level > 0)
}

/// True for formats restored through `pg_restore` (custom, tar, directory).
pub fn is_pg_restore_format(format: BackupFormat) -> bool {
    format != BackupFormat::Plain
}

/// Tools needed for the current action.
pub fn required_backup_tools(
    tab: BackupDialogTab,
    restore_format: Option<BackupFormat>,
) -> Vec<BackupToolName> {
    if tab == BackupDialogTab::Backup {
        return vec![BackupToolName::PgDump];
    }
    let Some(format) = restore_format else {
        return Vec::new();
    };
    if is_pg_restore_format(format) {
        vec![BackupToolName::PgRestore]
    } else {
        vec![BackupToolName::Psql]
    }
}

pub fn missing_backup_tools(
    status: &BackupToolsStatus,
    tools: &[BackupToolName],
) -> Vec<BackupToolName> {
    tools
        .iter()
        .copied()
        .filter(|tool| tool.info(status).is_none())
        .collect()
}

/// `17.2` when known, otherwise `version unknown` (or `Not found` for none).
pub fn tool_version_label(tool: Option<&ToolInfo>) -> String {
    let Some(tool) = tool else {
        return t!("backup.tools.version_not_found").to_string();
    };
    match tool
        .version
        .as_deref()
        .filter(|version| !version.is_empty())
    {
        Some(version) => version.to_string(),
        None => t!("backup.tools.version_unknown").to_string(),
    }
}

/// Join tool labels for sentences: `pg_restore and psql` / `a, b and c`.
pub fn join_tool_labels(tools: &[BackupToolName]) -> String {
    let labels: Vec<&str> = tools.iter().map(|tool| tool.label()).collect();
    match labels.as_slice() {
        [] => String::new(),
        [only] => (*only).to_string(),
        [rest @ .., last] => tf!("backup.tools.list_and", rest = rest.join(", "), last = last),
    }
}

/// Plain SQL restores cannot drop objects or skip ownership.
pub fn restore_options_for_format(format: BackupFormat, options: RestoreOptions) -> RestoreOptions {
    if is_pg_restore_format(format) {
        options
    } else {
        RestoreOptions {
            clean: false,
            no_owner: false,
            ..options
        }
    }
}

/// Format label for a picked restore source, with a gzip marker when compressed.
pub fn restore_source_label(picked: &PickedFile) -> String {
    let label = backup_format_label(picked.format);
    if picked.compressed {
        format!("{label} · gzip")
    } else {
        label.to_string()
    }
}

/// Append one log line, keeping only the most recent `limit` lines.
pub fn append_log_line(lines: &[String], line: &str, limit: usize) -> Vec<String> {
    let max = limit.max(1);
    if lines.len() < max {
        let mut out = lines.to_vec();
        out.push(line.to_string());
        return out;
    }
    let mut out: Vec<String> = lines[lines.len() - max + 1..].to_vec();
    out.push(line.to_string());
    out
}

/// Basename of a Windows or POSIX path.
pub fn file_name_from_path(path: &str) -> String {
    let parts: Vec<&str> = path
        .split(['\\', '/'])
        .filter(|part| !part.is_empty())
        .collect();
    match parts.last() {
        Some(last) => (*last).to_string(),
        None => path.to_string(),
    }
}

/// Tool needed for a restore source format.
pub fn restore_tool_for_format(format: BackupFormat) -> BackupToolName {
    match format {
        BackupFormat::Custom | BackupFormat::Tar | BackupFormat::Directory => {
            BackupToolName::PgRestore
        }
        BackupFormat::Plain => BackupToolName::Psql,
    }
}

// ---------------------------------------------------------------------------
// Event bridge
// ---------------------------------------------------------------------------

/// Shared thread-safe queue + waker between backup jobs and the UI thread.
#[derive(Clone, Default)]
pub struct BackupBridge {
    queue: Arc<Mutex<Vec<BackupEvent>>>,
    waker: Arc<Mutex<Option<Waker>>>,
}

impl BackupBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sink(&self) -> Arc<dyn BackupEventSink> {
        Arc::new(BackupSink {
            bridge: self.clone(),
        })
    }

    pub fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap_or_else(|err| err.into_inner()) = Some(waker);
    }

    pub fn push(&self, event: BackupEvent) {
        self.queue
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .push(event);
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    pub fn drain(&self) -> Vec<BackupEvent> {
        std::mem::take(&mut *self.queue.lock().unwrap_or_else(|err| err.into_inner()))
    }

    pub fn has_queued(&self) -> bool {
        !self
            .queue
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .is_empty()
    }

    pub fn clear(&self) {
        self.queue
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
    }
}

struct BackupSink {
    bridge: BackupBridge,
}

impl BackupEventSink for BackupSink {
    fn emit(&self, event: BackupEvent) {
        self.bridge.push(event);
    }
}

// ---------------------------------------------------------------------------
// UI state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Backup,
    Restore,
}

impl JobKind {
    pub fn is_backup(self) -> bool {
        self == JobKind::Backup
    }
}

#[derive(Clone, Debug)]
pub enum JobResult {
    Backup(BackupResult),
    Restore(RestoreResult),
}

impl JobResult {
    pub fn duration_ms(&self) -> u64 {
        match self {
            JobResult::Backup(result) => result.duration_ms,
            JobResult::Restore(result) => result.duration_ms,
        }
    }

    pub fn path(&self) -> &str {
        match self {
            JobResult::Backup(result) => &result.path,
            JobResult::Restore(result) => &result.path,
        }
    }

    pub fn warnings(&self) -> &[String] {
        match self {
            JobResult::Backup(result) => &result.warnings,
            JobResult::Restore(result) => &result.warnings,
        }
    }
}

#[derive(Clone, Debug)]
pub enum JobPhase {
    Idle,
    Running {
        kind: JobKind,
        picked: PickedFile,
    },
    Success {
        kind: JobKind,
        picked: PickedFile,
        result: JobResult,
    },
    Cancelled {
        kind: JobKind,
        picked: PickedFile,
    },
    Error {
        kind: JobKind,
        picked: PickedFile,
        error: DisplayError,
    },
}

impl JobPhase {
    pub fn running(&self) -> bool {
        matches!(self, JobPhase::Running { .. })
    }

    pub fn idle(&self) -> bool {
        matches!(self, JobPhase::Idle)
    }
}

/// Final task outcome for a backup/restore job.
pub struct BackupJobOutcome {
    pub kind: JobKind,
    pub picked: PickedFile,
    pub session_id: Option<Uuid>,
    pub result: Result<JobResult, CommandError>,
}

/// Backup/restore dialog state.
pub struct BackupUiState {
    pub tab: BackupDialogTab,

    // Tool discovery
    pub tools_status: Option<BackupToolsStatus>,
    pub tools_loading: bool,
    pub tools_error: Option<DisplayError>,
    pub tools_busy: bool,

    // Backup form
    pub format: BackupFormat,
    pub content: BackupContent,
    pub selected_schemas: Vec<String>,
    pub no_owner: bool,
    pub no_privileges: bool,
    pub plain_gzip: bool,
    pub plain_gzip_level: u8,
    pub custom_compression: Option<u8>,
    pub compression_select: SelectState,

    // Restore form
    pub restore_picked: Option<PickedFile>,
    pub clean: bool,
    pub restore_no_owner: bool,
    pub single_transaction: bool,
    pub stop_on_error: bool,

    // Shared job state
    pub phase: JobPhase,
    pub logs: Vec<String>,
    pub log_open: bool,
    pub job_id: Option<Uuid>,
    pub cancel_busy: bool,
    pub cancel_error: Option<DisplayError>,
    pub action_error: Option<DisplayError>,
    pub busy: bool,
}

impl Default for BackupUiState {
    fn default() -> Self {
        Self {
            tab: BackupDialogTab::Backup,
            tools_status: None,
            tools_loading: false,
            tools_error: None,
            tools_busy: false,
            format: BackupFormat::Custom,
            content: BackupContent::All,
            selected_schemas: Vec::new(),
            no_owner: false,
            no_privileges: false,
            plain_gzip: false,
            plain_gzip_level: 6,
            custom_compression: None,
            compression_select: SelectState::default(),
            restore_picked: None,
            clean: false,
            restore_no_owner: false,
            single_transaction: false,
            stop_on_error: true,
            phase: JobPhase::Idle,
            logs: Vec::new(),
            log_open: true,
            job_id: None,
            cancel_busy: false,
            cancel_error: None,
            action_error: None,
            busy: false,
        }
    }
}

impl BackupUiState {
    fn reset_for(&mut self, tab: BackupDialogTab) {
        let wake = self.compression_select;
        *self = Self {
            tab,
            compression_select: wake,
            ..Self::default()
        };
    }

    pub fn compression(&self) -> Option<u8> {
        if self.format == BackupFormat::Plain {
            self.plain_gzip.then_some(self.plain_gzip_level)
        } else {
            self.custom_compression
        }
    }

    pub fn restore_format(&self) -> Option<BackupFormat> {
        self.restore_picked.as_ref().map(|picked| picked.format)
    }
}

impl AppState {
    pub fn attach_backup_waker(&self, waker: Waker) {
        self.backup_bridge.set_waker(waker);
    }

    // -----------------------------------------------------------------------
    // Dialog lifecycle
    // -----------------------------------------------------------------------

    pub fn open_backup_dialog(&mut self, tab: BackupDialogTab) {
        let supported = self
            .conn
            .active()
            .is_some_and(|session| backup_supported(session.kind));
        if !supported {
            return;
        }
        self.backup.reset_for(tab);
        self.dialogs.close(DialogId::BackupRestoreConfirm);
        self.dialogs.open(DialogId::Backup);
        self.backup_load_tools();
    }

    pub fn backup_close_requested(&mut self) {
        if self.backup.phase.running() {
            return;
        }
        self.dialogs.close(DialogId::BackupRestoreConfirm);
        self.dialogs.close(DialogId::Backup);
    }

    pub fn backup_set_tab(&mut self, tab: BackupDialogTab) {
        if self.backup.phase.idle() {
            self.backup.tab = tab;
        }
    }

    pub fn backup_toggle_log(&mut self) {
        self.backup.log_open = !self.backup.log_open;
    }

    pub fn backup_load_tools(&mut self) {
        if self.backup.tools_loading {
            return;
        }
        if self.demo_mode {
            if self.backup.tools_status.is_none() {
                self.backup.tools_status = Some(crate::test_support::demo_tools_status());
            }
            self.backup.tools_loading = false;
            return;
        }
        self.backup.tools_loading = true;
        self.backup.tools_error = None;
        let core = Arc::clone(&self.core);
        bridge::run_latest(&self.backup_tools_load_task, core, move |core| async move {
            core_backup::tools_status(&core).await
        });
    }

    pub fn backup_pick_tools_dir(&mut self, tx: &mut Tx) {
        if self.backup.tools_busy || self.backup.tools_loading {
            return;
        }
        let options = rune::FileDialogOptions {
            title: t!("backup.file_dialog.tools_title").into(),
            confirm_label: Some(t!("backup.file_dialog.choose").into()),
            ..Default::default()
        };
        tx.open_folder(options, |s: &mut AppState, result, _tx| match result {
            Ok(Some(path)) => {
                s.backup.tools_busy = true;
                s.backup.tools_error = None;
                let core = Arc::clone(&s.core);
                bridge::run_latest(
                    &s.backup_tools_action_task,
                    (core, path),
                    move |(core, path)| async move {
                        core_backup::set_tools_dir(&core, path).await
                    },
                );
            }
            Ok(None) => {}
            Err(err) => {
                s.backup.tools_error = Some(DisplayError::from_message(tf!("backup.error.folder_dialog", cause = err)));
            }
        });
    }

    // -----------------------------------------------------------------------
    // Backup form
    // -----------------------------------------------------------------------

    pub fn backup_set_format(&mut self, format: BackupFormat) {
        self.backup.format = format;
        self.backup.compression_select.close();
    }

    pub fn backup_set_content(&mut self, content: BackupContent) {
        self.backup.content = content;
    }

    pub fn backup_toggle_schema(&mut self, name: &str) {
        if let Some(index) = self
            .backup
            .selected_schemas
            .iter()
            .position(|existing| existing == name)
        {
            self.backup.selected_schemas.remove(index);
        } else {
            self.backup.selected_schemas.push(name.to_string());
        }
    }

    pub fn backup_set_no_owner(&mut self, value: bool) {
        self.backup.no_owner = value;
    }

    pub fn backup_set_no_privileges(&mut self, value: bool) {
        self.backup.no_privileges = value;
    }

    pub fn backup_set_plain_gzip(&mut self, value: bool) {
        self.backup.plain_gzip = value;
    }

    pub fn backup_set_plain_gzip_level(&mut self, level: u8) {
        if matches!(level, 1 | 6 | 9) {
            self.backup.plain_gzip_level = level;
        }
    }

    pub fn backup_set_custom_compression(&mut self, level: Option<u8>) {
        self.backup.custom_compression = level;
    }

    pub fn backup_current_options(&self) -> BackupOptions {
        let known: std::collections::HashSet<&str> = self
            .explorer
            .schemas
            .iter()
            .map(|schema| schema.name.as_str())
            .collect();
        let schemas = self
            .backup
            .selected_schemas
            .iter()
            .filter(|name| known.contains(name.as_str()))
            .cloned()
            .collect();
        BackupOptions {
            format: self.backup.format,
            schemas,
            content: self.backup.content,
            no_owner: self.backup.no_owner,
            no_privileges: self.backup.no_privileges,
            compression: self.backup.compression(),
        }
    }

    pub fn backup_default_file_name(&self) -> String {
        let database = self
            .conn
            .active()
            .and_then(|session| self.conn.profile(session.profile_id))
            .map(|profile| profile.database.clone())
            .or_else(|| {
                self.conn
                    .active()
                    .map(|session| session.server_info.database.clone())
            })
            .unwrap_or_else(|| "database".to_string());
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        core_backup::args::default_backup_file_name(
            &database,
            self.backup.format,
            is_gzip_backup(self.backup.format, self.backup.compression()),
            unix_secs,
        )
    }

    /// Open the native save dialog for the backup destination.
    pub fn backup_begin_create(&mut self, tx: &mut Tx) {
        if self.backup.busy || self.backup.phase.running() || self.conn.active_session.is_none() {
            return;
        }
        self.backup.busy = true;
        self.backup.action_error = None;
        let format = self.backup.format;
        let compressed = is_gzip_backup(format, self.backup.compression());
        let file_name = self.backup_default_file_name();
        let (filter_name, extensions): (&str, &[&str]) = match format {
            BackupFormat::Custom => (t!("backup.filter.postgres_dump"), &["dump"]),
            BackupFormat::Plain if compressed => (t!("backup.filter.compressed_sql"), &["gz"]),
            BackupFormat::Plain => (t!("backup.filter.sql_script"), &["sql"]),
            BackupFormat::Tar => (t!("backup.filter.tar"), &["tar"]),
            BackupFormat::Directory => (t!("backup.filter.directory"), &["dir"]),
        };
        let mut options = rune::FileDialogOptions::new()
            .filter(filter_name, extensions)
            .confirm_label(t!("backup.file_dialog.backup"));
        options.title = t!("backup.file_dialog.save_title").into();
        options.file_name = Some(file_name);
        tx.save_file(options, move |s: &mut AppState, result, _tx| {
            s.backup_save_chosen(format, compressed, result);
        });
    }

    fn backup_save_chosen(
        &mut self,
        format: BackupFormat,
        compressed: bool,
        result: rune::FileDialogResult,
    ) {
        self.backup.busy = false;
        match result {
            Ok(Some(path)) => {
                match core_backup::register_save(&self.core, path, format, compressed) {
                    Ok(picked) => self.backup_run(picked),
                    Err(err) => {
                        self.backup.action_error = Some(DisplayError::from_command_error(&err));
                    }
                }
            }
            Ok(None) => {}
            Err(err) => {
                self.backup.action_error = Some(DisplayError::from_message(tf!(
                    "backup.error.save_dialog",
                    cause = err
                )));
            }
        }
    }

    /// Test/headless seam: register `path` as the chosen save destination and
    /// start a backup with the current form options.
    pub fn backup_accept_save_path(&mut self, path: std::path::PathBuf) {
        let format = self.backup.format;
        let compressed = is_gzip_backup(format, self.backup.compression());
        self.backup.busy = false;
        match core_backup::register_save(&self.core, path, format, compressed) {
            Ok(picked) => self.backup_run(picked),
            Err(err) => {
                self.backup.action_error = Some(DisplayError::from_command_error(&err));
            }
        }
    }

    pub fn backup_run(&mut self, picked: PickedFile) {
        let Some(session) = self.conn.active().cloned() else {
            return;
        };
        self.backup.action_error = None;
        self.backup.job_id = None;
        self.backup.cancel_busy = false;
        self.backup.cancel_error = None;
        self.backup.logs.clear();
        self.backup.log_open = true;
        self.backup.phase = JobPhase::Running {
            kind: JobKind::Backup,
            picked: picked.clone(),
        };
        let options = self.backup_current_options();
        let core = Arc::clone(&self.core);
        let sink = self.backup_bridge.sink();
        let session_id = session.session_id;
        let token = picked.token;
        bridge::run_latest(
            &self.backup_job_task,
            picked.clone(),
            move |picked| async move {
                let result = core_backup::create_backup(&core, session_id, token, options, sink)
                    .await
                    .map(JobResult::Backup);
                BackupJobOutcome {
                    kind: JobKind::Backup,
                    picked,
                    session_id: Some(session_id),
                    result,
                }
            },
        );
    }

    // -----------------------------------------------------------------------
    // Restore form
    // -----------------------------------------------------------------------

    pub fn backup_pick_restore_file(&mut self, tx: &mut Tx) {
        if self.backup.busy || self.backup.phase.running() {
            return;
        }
        self.backup.busy = true;
        self.backup.action_error = None;
        let options = rune::FileDialogOptions::new()
            .filter(
                t!("backup.filter.postgres_backup"),
                &["dump", "backup", "tar", "gz", "tgz", "sql"],
            )
            .filter(t!("backup.filter.postgres_dump"), &["dump", "backup"])
            .filter(t!("backup.filter.tar"), &["tar"])
            .filter(t!("backup.filter.gzip"), &["gz", "tgz"])
            .filter(t!("backup.filter.sql_script"), &["sql"])
            .filter(t!("backup.filter.all_files"), &["*"])
            .confirm_label(t!("common.action.open"));
        tx.open_file(options, |s: &mut AppState, result, _tx| {
            s.backup_restore_file_chosen(result);
        });
    }

    fn backup_restore_file_chosen(&mut self, result: rune::FileDialogResult) {
        self.backup.busy = false;
        match result {
            Ok(Some(path)) => match core_backup::register_restore(&self.core, path) {
                Ok(picked) => {
                    self.backup.restore_picked = Some(picked);
                    self.backup.action_error = None;
                }
                Err(err) => {
                    self.backup.action_error = Some(DisplayError::from_command_error(&err));
                }
            },
            Ok(None) => {}
            Err(err) => {
                self.backup.action_error = Some(DisplayError::from_message(tf!(
                    "backup.error.file_dialog",
                    cause = err
                )));
            }
        }
    }

    pub fn backup_pick_restore_dir(&mut self, tx: &mut Tx) {
        if self.backup.busy || self.backup.phase.running() {
            return;
        }
        self.backup.busy = true;
        self.backup.action_error = None;
        let options = rune::FileDialogOptions {
            title: t!("backup.file_dialog.folder_title").into(),
            confirm_label: Some(t!("backup.file_dialog.choose").into()),
            ..Default::default()
        };
        tx.open_folder(options, |s: &mut AppState, result, _tx| {
            s.backup_restore_dir_chosen(result);
        });
    }

    fn backup_restore_dir_chosen(&mut self, result: rune::FileDialogResult) {
        self.backup.busy = false;
        match result {
            Ok(Some(path)) => match core_backup::register_restore_dir(&self.core, path) {
                Ok(picked) => {
                    self.backup.restore_picked = Some(picked);
                    self.backup.action_error = None;
                }
                Err(err) => {
                    self.backup.action_error = Some(DisplayError::from_command_error(&err));
                }
            },
            Ok(None) => {}
            Err(err) => {
                self.backup.action_error = Some(DisplayError::from_message(tf!(
                    "backup.error.folder_dialog",
                    cause = err
                )));
            }
        }
    }

    pub fn backup_set_clean(&mut self, value: bool) {
        self.backup.clean = value;
    }

    pub fn backup_set_restore_no_owner(&mut self, value: bool) {
        self.backup.restore_no_owner = value;
    }

    pub fn backup_set_single_transaction(&mut self, value: bool) {
        self.backup.single_transaction = value;
    }

    pub fn backup_set_stop_on_error(&mut self, value: bool) {
        self.backup.stop_on_error = value;
    }

    pub fn backup_read_only_blocked(&self) -> bool {
        let Some(session) = self.conn.active() else {
            return false;
        };
        if session.access_mode == db_core::AccessMode::ReadOnly {
            return true;
        }
        self.conn
            .profile(session.profile_id)
            .is_some_and(|profile| profile.read_only)
    }

    pub fn backup_database_name(&self) -> String {
        self.conn
            .active()
            .and_then(|session| self.conn.profile(session.profile_id))
            .map(|profile| profile.database.clone())
            .or_else(|| {
                self.conn
                    .active()
                    .map(|session| session.server_info.database.clone())
            })
            .unwrap_or_default()
    }

    pub fn backup_host_name(&self) -> String {
        self.conn
            .active()
            .and_then(|session| {
                self.conn
                    .profile(session.profile_id)
                    .map(|profile| profile.host.clone())
                    .or_else(|| Some(session.profile_name.clone()))
            })
            .unwrap_or_default()
    }

    pub fn backup_restore_requested(&mut self) {
        if self.conn.active_session.is_none()
            || self.backup.restore_picked.is_none()
            || self.backup.phase.running()
            || self.backup_read_only_blocked()
            || !self.backup.phase.idle()
        {
            return;
        }
        self.dialogs.open(DialogId::BackupRestoreConfirm);
    }

    pub fn backup_restore_confirm_cancelled(&mut self) {
        self.dialogs.close(DialogId::BackupRestoreConfirm);
    }

    pub fn backup_confirm_restore(&mut self) {
        self.dialogs.close(DialogId::BackupRestoreConfirm);
        self.backup_run_restore();
    }

    pub fn backup_run_restore(&mut self) {
        let Some(session) = self.conn.active().cloned() else {
            return;
        };
        let Some(picked) = self.backup.restore_picked.clone() else {
            return;
        };
        self.backup.action_error = None;
        self.backup.job_id = None;
        self.backup.cancel_busy = false;
        self.backup.cancel_error = None;
        self.backup.logs.clear();
        self.backup.log_open = true;
        self.backup.phase = JobPhase::Running {
            kind: JobKind::Restore,
            picked: picked.clone(),
        };
        let options = restore_options_for_format(
            picked.format,
            RestoreOptions {
                clean: self.backup.clean,
                no_owner: self.backup.restore_no_owner,
                single_transaction: self.backup.single_transaction,
                exit_on_error: self.backup.stop_on_error,
            },
        );
        let core = Arc::clone(&self.core);
        let sink = self.backup_bridge.sink();
        let session_id = session.session_id;
        let token = picked.token;
        bridge::run_latest(
            &self.backup_job_task,
            picked.clone(),
            move |picked| async move {
                let result = core_backup::restore_backup(&core, session_id, token, options, sink)
                    .await
                    .map(JobResult::Restore);
                BackupJobOutcome {
                    kind: JobKind::Restore,
                    picked,
                    session_id: Some(session_id),
                    result,
                }
            },
        );
    }

    pub fn backup_cancel(&mut self) {
        let Some(job_id) = self.backup.job_id else {
            return;
        };
        if self.backup.cancel_busy {
            return;
        }
        self.backup.cancel_busy = true;
        self.backup.cancel_error = None;
        match core_backup::cancel_backup(&self.core, job_id) {
            Ok(()) => {}
            Err(err) => {
                self.backup.cancel_error = Some(DisplayError::from_command_error(&err));
            }
        }
        self.backup.cancel_busy = false;
    }

    // -----------------------------------------------------------------------
    // Poll
    // -----------------------------------------------------------------------

    /// Apply one finished job outcome (also used by headless tests to drive
    /// the cancellation/result views deterministically).
    pub fn backup_apply_job_outcome(&mut self, outcome: BackupJobOutcome) {
        self.backup.job_id = None;
        let BackupJobOutcome {
            kind,
            picked,
            session_id,
            result,
        } = outcome;
        match result {
            Ok(result) => {
                if kind == JobKind::Restore
                    && session_id.is_some()
                    && self.conn.active_session == session_id
                {
                    self.refresh_active();
                }
                self.backup.phase = JobPhase::Success {
                    kind,
                    picked,
                    result,
                };
            }
            Err(err) if err.kind_str() == "cancelled" => {
                self.backup.phase = JobPhase::Cancelled { kind, picked };
            }
            Err(err) => {
                self.backup.phase = JobPhase::Error {
                    kind,
                    picked,
                    error: DisplayError::from_command_error(&err),
                };
            }
        }
    }

    pub fn poll_backup(&mut self, _now: f64) -> bool {
        let mut changed = false;

        for event in self.backup_bridge.drain() {
            match event {
                BackupEvent::Started { job_id } => {
                    self.backup.job_id = Some(job_id);
                }
                BackupEvent::Log { line } => {
                    self.backup.logs = append_log_line(&self.backup.logs, &line, BACKUP_LOG_LIMIT);
                }
                BackupEvent::Finished => {}
            }
            changed = true;
        }

        if let Some(outcome) = self.backup_job_task.take() {
            self.backup_apply_job_outcome(outcome);
            changed = true;
        }

        if let Some(result) = self.backup_tools_load_task.take() {
            self.backup.tools_loading = false;
            match result {
                Ok(status) => {
                    self.backup.tools_status = Some(status);
                    self.backup.tools_error = None;
                }
                Err(err) => {
                    self.backup.tools_error = Some(DisplayError::from_command_error(&err));
                }
            }
            changed = true;
        }

        if let Some(result) = self.backup_tools_action_task.take() {
            self.backup.tools_busy = false;
            match result {
                Ok(status) => {
                    self.backup.tools_status = Some(status);
                    self.backup.tools_error = None;
                }
                Err(err) => {
                    self.backup.tools_error = Some(DisplayError::from_command_error(&err));
                }
            }
            changed = true;
        }

        changed
    }
}

/// Convenience `Latest` type alias used by `AppState`.
pub type BackupJobTask = Latest<BackupJobOutcome>;

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> BackupToolsStatus {
        BackupToolsStatus {
            tools_dir: None,
            pg_dump: Some(ToolInfo {
                path: r"C:\PG\bin\pg_dump.exe".into(),
                version: Some("17.2".into()),
            }),
            pg_restore: None,
            psql: Some(ToolInfo {
                path: r"C:\PG\bin\psql.exe".into(),
                version: None,
            }),
        }
    }

    #[test]
    fn backup_actions_are_postgres_only() {
        assert!(backup_supported(db_core::DbKind::Postgres));
        assert!(!backup_supported(db_core::DbKind::MySql));
    }

    #[test]
    fn backup_dialog_refuses_mysql_sessions() {
        let mut s = crate::test_support::demo_state();
        let session_id = crate::test_support::demo_session_id();
        for session in &mut s.conn.sessions {
            if session.session_id == session_id {
                session.kind = db_core::DbKind::MySql;
                session.server_info.kind = db_core::DbKind::MySql;
            }
        }
        s.open_backup_dialog(BackupDialogTab::Backup);
        assert!(!s.dialogs.contains(DialogId::Backup));
    }

    #[test]
    fn required_tools_match_backup_and_restore_formats() {
        assert_eq!(
            required_backup_tools(BackupDialogTab::Backup, None),
            vec![BackupToolName::PgDump]
        );
        assert_eq!(
            required_backup_tools(BackupDialogTab::Backup, Some(BackupFormat::Custom)),
            vec![BackupToolName::PgDump]
        );
        assert_eq!(
            required_backup_tools(BackupDialogTab::Restore, Some(BackupFormat::Custom)),
            vec![BackupToolName::PgRestore]
        );
        assert_eq!(
            required_backup_tools(BackupDialogTab::Restore, Some(BackupFormat::Tar)),
            vec![BackupToolName::PgRestore]
        );
        assert_eq!(
            required_backup_tools(BackupDialogTab::Restore, Some(BackupFormat::Directory)),
            vec![BackupToolName::PgRestore]
        );
        assert_eq!(
            required_backup_tools(BackupDialogTab::Restore, Some(BackupFormat::Plain)),
            vec![BackupToolName::Psql]
        );
        assert!(required_backup_tools(BackupDialogTab::Restore, None).is_empty());
    }

    #[test]
    fn pg_restore_format_and_compression_options() {
        assert!(is_pg_restore_format(BackupFormat::Custom));
        assert!(is_pg_restore_format(BackupFormat::Tar));
        assert!(is_pg_restore_format(BackupFormat::Directory));
        assert!(!is_pg_restore_format(BackupFormat::Plain));

        assert_eq!(
            BACKUP_COMPRESSION_OPTIONS,
            &[
                (None, "Default (pg_dump)"),
                (Some(0), "None (0)"),
                (Some(1), "Fast (1)"),
                (Some(6), "Balanced (6)"),
                (Some(9), "Maximum (9)"),
            ]
        );
        assert!(is_gzip_backup(BackupFormat::Plain, Some(1)));
        assert!(is_gzip_backup(BackupFormat::Plain, Some(6)));
        assert!(is_gzip_backup(BackupFormat::Plain, Some(9)));
        assert!(!is_gzip_backup(BackupFormat::Plain, Some(0)));
        assert!(!is_gzip_backup(BackupFormat::Plain, None));
        assert!(!is_gzip_backup(BackupFormat::Custom, Some(9)));
        assert!(!is_gzip_backup(BackupFormat::Custom, None));
    }

    #[test]
    fn missing_tools_reports_only_not_found() {
        let status = status();
        assert!(missing_backup_tools(&status, &[BackupToolName::PgDump]).is_empty());
        assert_eq!(
            missing_backup_tools(&status, &[BackupToolName::PgRestore]),
            vec![BackupToolName::PgRestore]
        );
        assert_eq!(
            missing_backup_tools(
                &status,
                &[
                    BackupToolName::PgDump,
                    BackupToolName::PgRestore,
                    BackupToolName::Psql
                ]
            ),
            vec![BackupToolName::PgRestore]
        );
    }

    #[test]
    fn version_and_join_labels() {
        let status = status();
        assert_eq!(
            tool_version_label(status.pg_dump.as_ref()),
            "17.2".to_string()
        );
        assert_eq!(
            tool_version_label(status.psql.as_ref()),
            "version unknown".to_string()
        );
        assert_eq!(tool_version_label(None), "Not found".to_string());

        assert_eq!(join_tool_labels(&[BackupToolName::PgRestore]), "pg_restore");
        assert_eq!(
            join_tool_labels(&[BackupToolName::PgRestore, BackupToolName::Psql]),
            "pg_restore and psql"
        );
        assert_eq!(
            join_tool_labels(&[
                BackupToolName::PgDump,
                BackupToolName::PgRestore,
                BackupToolName::Psql
            ]),
            "pg_dump, pg_restore and psql"
        );
    }

    #[test]
    fn restore_options_are_cleared_for_plain_sql_only() {
        let options = RestoreOptions {
            clean: true,
            no_owner: true,
            single_transaction: true,
            exit_on_error: false,
        };
        assert_eq!(
            restore_options_for_format(BackupFormat::Custom, options.clone()),
            options
        );
        assert_eq!(
            restore_options_for_format(BackupFormat::Tar, options.clone()),
            options
        );
        assert_eq!(
            restore_options_for_format(BackupFormat::Directory, options.clone()),
            options
        );
        assert_eq!(
            restore_options_for_format(BackupFormat::Plain, options),
            RestoreOptions {
                clean: false,
                no_owner: false,
                single_transaction: true,
                exit_on_error: false
            }
        );
    }

    #[test]
    fn restore_source_labels_append_gzip() {
        let base = PickedFile {
            token: Uuid::nil(),
            file_name: "backup.dump".into(),
            format: BackupFormat::Custom,
            size_bytes: Some(1024),
            compressed: false,
        };
        assert_eq!(restore_source_label(&base), "Custom (.dump)");
        assert_eq!(
            restore_source_label(&PickedFile {
                file_name: "backup.tar.gz".into(),
                format: BackupFormat::Tar,
                compressed: true,
                ..base.clone()
            }),
            "Tar (.tar) · gzip"
        );
        assert_eq!(
            restore_source_label(&PickedFile {
                file_name: "backup.sql.gz".into(),
                format: BackupFormat::Plain,
                compressed: true,
                ..base.clone()
            }),
            "Plain SQL (.sql) · gzip"
        );
        assert_eq!(
            restore_source_label(&PickedFile {
                file_name: "backup_dir".into(),
                format: BackupFormat::Directory,
                size_bytes: Some(4096),
                ..base
            }),
            "Directory"
        );
    }

    #[test]
    fn append_log_line_caps_at_limit_and_default_2000() {
        assert_eq!(
            append_log_line(&["a".into()], "b", 3),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            append_log_line(&["a".into(), "b".into(), "c".into()], "d", 3),
            vec!["b".to_string(), "c".to_string(), "d".to_string()]
        );
        assert_eq!(append_log_line(&[], "x", BACKUP_LOG_LIMIT).len(), 1);
        assert_eq!(BACKUP_LOG_LIMIT, 2000);

        let mut lines: Vec<String> = Vec::new();
        for index in 0..2005 {
            lines = append_log_line(&lines, &format!("line {index}"), BACKUP_LOG_LIMIT);
        }
        assert_eq!(lines.len(), 2000);
        assert_eq!(lines[0], "line 5");
        assert_eq!(lines[1999], "line 2004");
    }

    #[test]
    fn file_name_from_windows_and_posix_paths() {
        assert_eq!(
            file_name_from_path(r"C:\Users\demo\Documents\dump.dump"),
            "dump.dump"
        );
        assert_eq!(file_name_from_path("/tmp/backups/app.sql"), "app.sql");
        assert_eq!(file_name_from_path("plain.sql"), "plain.sql");
    }

    #[test]
    fn bridge_forwards_and_drains_events() {
        let bridge = BackupBridge::new();
        let sink = bridge.sink();
        sink.emit(BackupEvent::Started {
            job_id: Uuid::from_u128(7),
        });
        sink.emit(BackupEvent::Log {
            line: "pg_dump: reading schemas".into(),
        });
        let drained = bridge.drain();
        assert_eq!(drained.len(), 2);
        assert!(bridge.drain().is_empty());
        assert!(!bridge.has_queued());
    }

    #[test]
    fn ui_state_compression_tracks_format() {
        let mut state = BackupUiState::default();
        assert_eq!(state.compression(), None);
        state.custom_compression = Some(9);
        assert_eq!(state.compression(), Some(9));
        state.format = BackupFormat::Plain;
        assert_eq!(state.compression(), None);
        state.plain_gzip = true;
        assert_eq!(state.compression(), Some(6));
        state.plain_gzip_level = 1;
        assert_eq!(state.compression(), Some(1));
    }
}
