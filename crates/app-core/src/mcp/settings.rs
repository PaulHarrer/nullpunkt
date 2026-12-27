//! Persistent MCP settings store.
//!
//! Settings live as pretty JSON at `<app_config_dir>/mcp.json`:
//!
//! ```json
//! { "version": 1, "enabled": false, "exposedProfileIds": [] }
//! ```
//!
//! * Missing file → defaults (disabled, no exposed profiles).
//! * Writes are atomic: the JSON is written and `sync_all`ed to a
//!   `NamedTempFile` in the same directory, then persisted over `mcp.json`.
//! * The in-memory state is updated only after the file write succeeds.
//! * Corrupt JSON or an unknown `version` is moved aside to
//!   `mcp.json.corrupt-<unix millis>`; only the backup path is logged and the
//!   store starts with defaults (disabled). If the backup rename fails, loading
//!   returns an error so nothing is overwritten.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use db_core::DbError;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Schema version of `mcp.json`.
pub const MCP_FILE_VERSION: u32 = 1;

/// In-memory / on-disk MCP settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpSettings {
    pub enabled: bool,
    pub exposed_profile_ids: Vec<Uuid>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpFile {
    version: u32,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    exposed_profile_ids: Vec<Uuid>,
}

/// JSON-file-backed MCP settings store. Cheap to share behind `&self`.
pub struct McpSettingsStore {
    path: PathBuf,
    settings: Mutex<McpSettings>,
}

impl McpSettingsStore {
    /// Load the store from `path`.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, DbError> {
        let path = path.into();
        let settings = match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<McpFile>(&content) {
                Ok(file) if file.version == MCP_FILE_VERSION => McpSettings {
                    enabled: file.enabled,
                    exposed_profile_ids: file.exposed_profile_ids,
                },
                Ok(_) | Err(_) => backup_corrupt(&path)?,
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => McpSettings::default(),
            Err(err) => {
                return Err(DbError::Io(format!(
                    "failed to read MCP settings file {}: {err}",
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

    fn lock(&self) -> Result<MutexGuard<'_, McpSettings>, DbError> {
        self.settings
            .lock()
            .map_err(|_| DbError::Internal("MCP settings lock poisoned".into()))
    }

    /// Current settings snapshot.
    pub fn get(&self) -> Result<McpSettings, DbError> {
        Ok(self.lock()?.clone())
    }

    /// Enable or disable the MCP endpoint.
    pub fn set_enabled(&self, enabled: bool) -> Result<McpSettings, DbError> {
        self.update(|next| next.enabled = enabled)
    }

    /// Add or remove a profile from the exposed list.
    pub fn set_exposed(&self, profile_id: Uuid, exposed: bool) -> Result<McpSettings, DbError> {
        self.update(|next| {
            if exposed {
                if !next.exposed_profile_ids.contains(&profile_id) {
                    next.exposed_profile_ids.push(profile_id);
                }
            } else {
                next.exposed_profile_ids.retain(|id| *id != profile_id);
            }
        })
    }

    /// Remove a profile id from the exposed list (profile deletion hook).
    pub fn remove_profile(&self, profile_id: Uuid) -> Result<McpSettings, DbError> {
        self.set_exposed(profile_id, false)
    }

    fn update(&self, mutate: impl FnOnce(&mut McpSettings)) -> Result<McpSettings, DbError> {
        let mut guard = self.lock()?;
        let mut next = guard.clone();
        mutate(&mut next);
        persist(&self.path, &next)?;
        *guard = next.clone();
        Ok(next)
    }
}

/// Move a corrupt `mcp.json` aside and start with defaults (disabled).
fn backup_corrupt(path: &Path) -> Result<McpSettings, DbError> {
    let millis = super::now_millis();
    let backup_name = format!("mcp.json.corrupt-{millis}");
    let backup_path = path.with_file_name(backup_name);
    fs::rename(path, &backup_path).map_err(|err| {
        DbError::Io(format!(
            "failed to back up corrupt MCP settings file {}: {err}",
            path.display()
        ))
    })?;
    tracing::warn!(
        backup = %backup_path.display(),
        "MCP settings file is corrupt; backed it up and starting with MCP disabled"
    );
    Ok(McpSettings::default())
}

fn persist(path: &Path, settings: &McpSettings) -> Result<(), DbError> {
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

    let file = McpFile {
        version: MCP_FILE_VERSION,
        enabled: settings.enabled,
        exposed_profile_ids: settings.exposed_profile_ids.clone(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)
        .map_err(|err| DbError::Internal(format!("failed to serialize MCP settings: {err}")))?;
    bytes.push(b'\n');

    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|err| {
        DbError::Io(format!(
            "failed to create temporary MCP settings file in {}: {err}",
            dir.display()
        ))
    })?;
    temp.write_all(&bytes)
        .map_err(|err| DbError::Io(format!("failed to write MCP settings file: {err}")))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| DbError::Io(format!("failed to sync MCP settings file: {err}")))?;
    temp.persist(path).map_err(|err| {
        DbError::Io(format!(
            "failed to replace MCP settings file {}: {}",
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
    fn missing_file_uses_disabled_defaults() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mcp.json");
        let store = McpSettingsStore::load(&path).unwrap();
        assert_eq!(store.get().unwrap(), McpSettings::default());
        assert!(!store.get().unwrap().enabled);
        assert!(store.get().unwrap().exposed_profile_ids.is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn settings_round_trip_through_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mcp.json");
        let store = McpSettingsStore::load(&path).unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();

        let updated = store.set_enabled(true).unwrap();
        assert!(updated.enabled);
        store.set_exposed(a, true).unwrap();
        store.set_exposed(b, true).unwrap();
        store.set_exposed(a, true).unwrap();
        assert_eq!(store.get().unwrap().exposed_profile_ids, vec![a, b]);

        let raw = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["enabled"], true);
        assert_eq!(parsed["exposedProfileIds"].as_array().unwrap().len(), 2);

        let reloaded = McpSettingsStore::load(&path).unwrap();
        assert_eq!(reloaded.get().unwrap(), store.get().unwrap());

        store.set_exposed(a, false).unwrap();
        store.set_exposed(a, false).unwrap();
        assert_eq!(store.get().unwrap().exposed_profile_ids, vec![b]);

        store.remove_profile(b).unwrap();
        store.set_enabled(false).unwrap();
        let reloaded = McpSettingsStore::load(&path).unwrap();
        assert!(!reloaded.get().unwrap().enabled);
        assert!(reloaded.get().unwrap().exposed_profile_ids.is_empty());

        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "mcp.json")
            .collect();
        assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
    }

    #[test]
    fn corrupt_file_is_backed_up_and_disabled() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mcp.json");
        fs::write(&path, b"{ definitely not json").unwrap();

        let store = McpSettingsStore::load(&path).unwrap();
        assert_eq!(store.get().unwrap(), McpSettings::default());
        assert!(!path.exists());

        let backups: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("mcp.json.corrupt-"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read_to_string(&backups[0]).unwrap(),
            "{ definitely not json"
        );

        store.set_enabled(true).unwrap();
        let reloaded = McpSettingsStore::load(&path).unwrap();
        assert!(reloaded.get().unwrap().enabled);
    }

    #[test]
    fn unknown_version_is_treated_as_corrupt() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mcp.json");
        fs::write(&path, br#"{ "version": 99, "enabled": true }"#).unwrap();

        let store = McpSettingsStore::load(&path).unwrap();
        assert!(!store.get().unwrap().enabled);
        assert!(!path.exists());
        assert!(fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("mcp.json.corrupt-")
        }));
    }
}
