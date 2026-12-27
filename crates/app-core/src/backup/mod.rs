//! PostgreSQL database backup & restore through the external `pg_dump`,
//! `pg_restore` and `psql` tools.
//!
//! * [`tools`] — discovery of the client tools (configured dir, `PATH`,
//!   well-known install locations) and `--version` parsing.
//! * [`settings`] — atomic `<app_config_dir>/backup.json` store
//!   (`{ "version": 1, "toolsDir": null }`).
//! * [`args`] — pure argument/environment builders, validation and helpers.
//! * [`runner`] — spawns the tool, streams output lines (and optionally
//!   gzip-decompresses a restore source into stdin), supports cancellation.
//! * [`ops`] — command logic over [`crate::state::AppState`].
//!
//! Backups are written in custom (`PGDMP`) or plain SQL format. Restore
//! accepts custom, plain SQL, pg_dump tar format (a tar archive whose first
//! entry is `toc.dat`) and directory format (a folder containing `toc.dat`);
//! custom/tar/plain inputs may be gzip-compressed and are streamed through the
//! tool's stdin. Zip archives and tarballs of directory dumps are rejected
//! with a clear message.
//!
//! Security model: the frontend has no filesystem permissions and never sends
//! raw paths. Native dialogs are opened from Rust; a picked file (or folder)
//! is exchanged for a one-time UUID token stored in [`BackupState`] and
//! consumed on use. Passwords come from the OS keyring and are passed to the
//! child process only through the `PGPASSWORD` environment variable, never as
//! a CLI argument and never logged. Restore is refused for read-only profiles,
//! and both backup and restore are refused for connections with an enabled SSH
//! tunnel.

pub mod args;
pub mod ops;
pub mod runner;
pub mod settings;
pub mod tools;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use db_core::DbError;
use tokio::sync::oneshot;
use uuid::Uuid;

pub use ops::{
    cancel_backup, create_backup, default_backup_file_name, register_restore, register_restore_dir,
    register_save, reset_tools_dir, restore_backup, set_tools_dir, tools_status,
};
pub use settings::{BackupSettings, BackupSettingsStore};

use crate::dto::{BackupEvent, BackupFormat};

/// Windows process creation flag that prevents a console window from flashing
/// when spawning a console tool from the GUI app.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Destination for [`BackupEvent`]s. Abstracted so tests can capture events
/// without a UI channel.
pub trait BackupEventSink: Send + Sync {
    fn emit(&self, event: BackupEvent);
}

/// Whether a picked file was selected as a backup destination or a restore
/// source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickedKind {
    Save,
    Restore,
}

/// A file or folder selected through a native dialog from Rust.
#[derive(Clone, Debug)]
pub struct PickedEntry {
    pub path: PathBuf,
    pub kind: PickedKind,
    pub format: BackupFormat,
    /// True when the file is gzip-compressed: a restore source streamed
    /// through stdin after decompression, or a save destination that will
    /// receive gzip-compressed plain SQL output.
    pub compressed: bool,
}

/// Backup-related runtime state: settings store, picked file
/// tokens and running job cancellation handles.
pub struct BackupState {
    pub settings: BackupSettingsStore,
    picked: Mutex<HashMap<Uuid, PickedEntry>>,
    jobs: Mutex<HashMap<Uuid, oneshot::Sender<()>>>,
}

impl BackupState {
    /// Load `backup.json` from `config_dir` and initialize empty runtime state.
    pub fn new(config_dir: &Path) -> Result<Self, DbError> {
        let settings = BackupSettingsStore::load(config_dir.join("backup.json"))?;
        Ok(Self {
            settings,
            picked: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
        })
    }

    fn picked_lock(&self) -> Result<MutexGuard<'_, HashMap<Uuid, PickedEntry>>, DbError> {
        self.picked
            .lock()
            .map_err(|_| DbError::Internal("backup file selection lock poisoned".into()))
    }

    fn jobs_lock(&self) -> Result<MutexGuard<'_, HashMap<Uuid, oneshot::Sender<()>>>, DbError> {
        self.jobs
            .lock()
            .map_err(|_| DbError::Internal("backup job lock poisoned".into()))
    }

    /// Store a picked file under a fresh one-time token.
    pub fn insert_picked(&self, entry: PickedEntry) -> Result<Uuid, DbError> {
        let token = Uuid::new_v4();
        self.picked_lock()?.insert(token, entry);
        Ok(token)
    }

    /// Consume a picked file token. The entry is removed only when the token
    /// exists and matches the expected kind; an invalid or wrong-kind token
    /// leaves the map untouched.
    pub fn take_picked(&self, token: Uuid, expected: PickedKind) -> Result<PickedEntry, DbError> {
        let mut guard = self.picked_lock()?;
        match guard.remove(&token) {
            Some(entry) if entry.kind == expected => Ok(entry),
            Some(entry) => {
                guard.insert(token, entry);
                Err(DbError::InvalidInput(
                    "file selection is not valid for this operation".into(),
                ))
            }
            None => Err(DbError::InvalidInput(
                "file selection has expired or is invalid; pick the file again".into(),
            )),
        }
    }

    /// Look up a picked file token without consuming it. Uses the same
    /// validation rules as [`Self::take_picked`].
    pub fn peek_picked(&self, token: Uuid, expected: PickedKind) -> Result<PickedEntry, DbError> {
        let guard = self.picked_lock()?;
        match guard.get(&token) {
            Some(entry) if entry.kind == expected => Ok(entry.clone()),
            Some(_) => Err(DbError::InvalidInput(
                "file selection is not valid for this operation".into(),
            )),
            None => Err(DbError::InvalidInput(
                "file selection has expired or is invalid; pick the file again".into(),
            )),
        }
    }

    /// Register a running job's cancellation sender.
    pub fn register_job(&self, job_id: Uuid, cancel: oneshot::Sender<()>) -> Result<(), DbError> {
        self.jobs_lock()?.insert(job_id, cancel);
        Ok(())
    }

    /// Remove a finished job from the cancellation map (ignores poisoning so
    /// it is safe to call from `Drop`).
    pub fn unregister_job(&self, job_id: Uuid) {
        if let Ok(mut guard) = self.jobs.lock() {
            guard.remove(&job_id);
        }
    }

    /// Signal a running job to cancel. Returns `NotFound` when no such job is
    /// running (already finished or unknown).
    pub fn cancel_job(&self, job_id: Uuid) -> Result<(), DbError> {
        let sender = self.jobs_lock()?.remove(&job_id);
        match sender {
            Some(cancel) => {
                let _ = cancel.send(());
                Ok(())
            }
            None => Err(DbError::NotFound("backup job not found".into())),
        }
    }
}
