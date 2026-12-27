//! Persistent backup settings store.
//!
//! Settings live as pretty JSON at `<app_config_dir>/backup.json`:
//!
//! ```json
//! { "version": 1, "toolsDir": null }
//! ```
//!
//! * Missing file → defaults (`toolsDir: None`, i.e. auto-discovery).
//! * Writes are atomic: the JSON is written and `sync_all`ed to a
//!   `NamedTempFile` in the same directory, then persisted over `backup.json`.
//! * The in-memory state changes only after the file write succeeds.
//! * Corrupt JSON or an unknown `version` is moved aside to
//!   `backup.json.corrupt-<unix millis>`; only the backup path is logged and the
//!   store starts with defaults. If the backup rename fails, loading returns an
//!   error so nothing is overwritten.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use db_core::DbError;
use serde::{Deserialize, Serialize};

/// Schema version of `backup.json`.
pub const BACKUP_FILE_VERSION: u32 = 1;

/// In-memory / on-disk backup settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupSettings {
    /// User-configured PostgreSQL tools directory (searched before `PATH`).
    pub tools_dir: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupFile {
    version: u32,
    #[serde(default)]
    tools_dir: Option<PathBuf>,
}

/// JSON-file-backed backup settings store. Cheap to share behind `&self`.
pub struct BackupSettingsStore {
    path: PathBuf,
    settings: Mutex<BackupSettings>,
}

impl BackupSettingsStore {
    /// Load the store from `path`.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, DbError> {
        let path = path.into();
        let settings = match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<BackupFile>(&content) {
                Ok(file) if file.version == BACKUP_FILE_VERSION => BackupSettings {
                    tools_dir: file.tools_dir,
                },
                Ok(_) | Err(_) => backup_corrupt(&path)?,
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BackupSettings::default(),
            Err(err) => {
                return Err(DbError::Io(format!(
                    "failed to read backup settings file {}: {err}",
                    path.display()
                )));
            }
        };
        Ok(Self {
            path,
            settings: Mutex::new(settings),
        })
    }

    /// Path of the backing JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> Result<MutexGuard<'_, BackupSettings>, DbError> {
        self.settings
            .lock()
            .map_err(|_| DbError::Internal("backup settings lock poisoned".into()))
    }

    /// Current settings snapshot.
    pub fn get(&self) -> Result<BackupSettings, DbError> {
        Ok(self.lock()?.clone())
    }

    /// Set (or clear) the user-configured tools directory.
    pub fn set_tools_dir(&self, dir: Option<PathBuf>) -> Result<BackupSettings, DbError> {
        let mut guard = self.lock()?;
        let next = BackupSettings { tools_dir: dir };
        persist(&self.path, &next)?;
        *guard = next.clone();
        Ok(next)
    }
}

/// Move a corrupt `backup.json` aside and start with defaults.
fn backup_corrupt(path: &Path) -> Result<BackupSettings, DbError> {
    let millis = crate::mcp::now_millis();
    let backup_name = format!("backup.json.corrupt-{millis}");
    let backup_path = path.with_file_name(backup_name);
    fs::rename(path, &backup_path).map_err(|err| {
        DbError::Io(format!(
            "failed to back up corrupt backup settings file {}: {err}",
            path.display()
        ))
    })?;
    tracing::warn!(
        backup = %backup_path.display(),
        "backup settings file is corrupt; backed it up and starting with defaults"
    );
    Ok(BackupSettings::default())
}

fn persist(path: &Path, settings: &BackupSettings) -> Result<(), DbError> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir).map_err(|err| {
        DbError::Io(format!(
            "failed to create config directory {}: {err}",
            dir.display()
        ))
    })?;

    let file = BackupFile {
        version: BACKUP_FILE_VERSION,
        tools_dir: settings.tools_dir.clone(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)
        .map_err(|err| DbError::Internal(format!("failed to serialize backup settings: {err}")))?;
    bytes.push(b'\n');

    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|err| {
        DbError::Io(format!(
            "failed to create temporary backup settings file in {}: {err}",
            dir.display()
        ))
    })?;
    temp.write_all(&bytes)
        .map_err(|err| DbError::Io(format!("failed to write backup settings file: {err}")))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| DbError::Io(format!("failed to sync backup settings file: {err}")))?;
    temp.persist(path).map_err(|err| {
        DbError::Io(format!(
            "failed to replace backup settings file {}: {}",
            path.display(),
            err.error
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn missing_file_uses_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("backup.json");
        let store = BackupSettingsStore::load(&path).unwrap();
        assert_eq!(store.get().unwrap(), BackupSettings::default());
        assert!(store.get().unwrap().tools_dir.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn tools_dir_round_trip_through_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("backup.json");
        let store = BackupSettingsStore::load(&path).unwrap();
        let tools = dir.path().join("pg-bin");

        store.set_tools_dir(Some(tools.clone())).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["toolsDir"], tools.to_string_lossy().as_ref());

        let reloaded = BackupSettingsStore::load(&path).unwrap();
        assert_eq!(reloaded.get().unwrap().tools_dir, Some(tools));

        store.set_tools_dir(None).unwrap();
        let reloaded = BackupSettingsStore::load(&path).unwrap();
        assert!(reloaded.get().unwrap().tools_dir.is_none());

        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "backup.json" && name != "pg-bin")
            .collect();
        assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
    }

    #[test]
    fn corrupt_file_is_backed_up_and_defaults_restored() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("backup.json");
        fs::write(&path, b"{ not json").unwrap();

        let store = BackupSettingsStore::load(&path).unwrap();
        assert_eq!(store.get().unwrap(), BackupSettings::default());
        assert!(!path.exists());
        assert!(fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("backup.json.corrupt-")
        }));

        store
            .set_tools_dir(Some(PathBuf::from("/opt/pg/bin")))
            .unwrap();
        let reloaded = BackupSettingsStore::load(&path).unwrap();
        assert_eq!(
            reloaded.get().unwrap().tools_dir,
            Some(PathBuf::from("/opt/pg/bin"))
        );
    }
}
