//! Persistent profile store.
//!
//! Profiles are saved as pretty-printed JSON at `<app_config_dir>/profiles.json`:
//!
//! ```json
//! { "version": 1, "profiles": [ ... ] }
//! ```
//!
//! * The file never contains secrets: [`ConnectionProfile`] has no password
//!   field, and the store only serializes profiles.
//! * Writes are atomic: the new JSON is written and synced to a temporary file
//!   in the same directory, then atomically renamed over `profiles.json`.
//! * A missing file is an empty profile list.
//! * A corrupt file is never silently overwritten: it is moved aside to
//!   `profiles.json.corrupt-<timestamp>` and the store starts empty. Only a
//!   warning with the backup path is logged, never file content.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use db_core::{ConnectionProfile, DbError};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Schema version of `profiles.json`.
pub const PROFILES_FILE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct ProfilesFile {
    version: u32,
    profiles: Vec<ConnectionProfile>,
}

/// JSON-file-backed profile store. Cheap to share behind `&self`.
pub struct ProfileStore {
    path: PathBuf,
    profiles: Mutex<Vec<ConnectionProfile>>,
}

impl ProfileStore {
    /// Load the store from `path`.
    ///
    /// Returns an error only if an existing file is unreadable or if a corrupt
    /// file could not be moved aside; in that case nothing is overwritten.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, DbError> {
        let path = path.into();
        let profiles = match fs::read_to_string(&path) {
            Ok(content) => match serde_json::from_str::<ProfilesFile>(&content) {
                Ok(file) if file.version == PROFILES_FILE_VERSION => file.profiles,
                Ok(_) | Err(_) => backup_corrupt(&path)?,
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                return Err(DbError::Io(format!(
                    "failed to read profiles file {}: {err}",
                    path.display()
                )));
            }
        };
        Ok(Self {
            path,
            profiles: Mutex::new(profiles),
        })
    }

    /// Path of the backing JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> Result<MutexGuard<'_, Vec<ConnectionProfile>>, DbError> {
        self.profiles
            .lock()
            .map_err(|_| DbError::Internal("profile store lock poisoned".into()))
    }

    /// All profiles, in insertion order.
    pub fn list(&self) -> Result<Vec<ConnectionProfile>, DbError> {
        Ok(self.lock()?.clone())
    }

    /// Look up a profile by id.
    pub fn get(&self, id: Uuid) -> Result<Option<ConnectionProfile>, DbError> {
        Ok(self.lock()?.iter().find(|p| p.id == id).cloned())
    }

    /// Insert a new profile or replace the existing one with the same id.
    ///
    /// The file is persisted before the in-memory list changes, so a failed
    /// write leaves the store consistent with the file on disk.
    pub fn upsert(&self, profile: ConnectionProfile) -> Result<ConnectionProfile, DbError> {
        let mut guard = self.lock()?;
        let mut next = guard.clone();
        match next.iter_mut().find(|p| p.id == profile.id) {
            Some(existing) => *existing = profile.clone(),
            None => next.push(profile.clone()),
        }
        persist(&self.path, &next)?;
        *guard = next;
        Ok(profile)
    }

    /// Remove the profile with `id`; returns the removed profile if present.
    pub fn remove(&self, id: Uuid) -> Result<Option<ConnectionProfile>, DbError> {
        let mut guard = self.lock()?;
        let mut next = guard.clone();
        let Some(index) = next.iter().position(|p| p.id == id) else {
            return Ok(None);
        };
        let removed = next.remove(index);
        persist(&self.path, &next)?;
        *guard = next;
        Ok(Some(removed))
    }
}

/// Move a corrupt profiles file aside and start with an empty store.
fn backup_corrupt(path: &Path) -> Result<Vec<ConnectionProfile>, DbError> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let backup_name = format!("profiles.json.corrupt-{millis}");
    let backup_path = path.with_file_name(backup_name);
    fs::rename(path, &backup_path).map_err(|err| {
        DbError::Io(format!(
            "failed to back up corrupt profiles file {}: {err}",
            path.display()
        ))
    })?;
    tracing::warn!(
        backup = %backup_path.display(),
        "profiles file is corrupt; backed it up and starting with an empty profile list"
    );
    Ok(Vec::new())
}

fn persist(path: &Path, profiles: &[ConnectionProfile]) -> Result<(), DbError> {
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

    let file = ProfilesFile {
        version: PROFILES_FILE_VERSION,
        profiles: profiles.to_vec(),
    };
    let mut bytes = serde_json::to_vec_pretty(&file)
        .map_err(|err| DbError::Internal(format!("failed to serialize profiles: {err}")))?;
    bytes.push(b'\n');

    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|err| {
        DbError::Io(format!(
            "failed to create temporary profiles file in {}: {err}",
            dir.display()
        ))
    })?;
    temp.write_all(&bytes)
        .map_err(|err| DbError::Io(format!("failed to write profiles file: {err}")))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| DbError::Io(format!("failed to sync profiles file: {err}")))?;
    // `persist` atomically replaces an existing file (MoveFileEx on Windows,
    // rename on Unix).
    temp.persist(path).map_err(|err| {
        DbError::Io(format!(
            "failed to replace profiles file {}: {}",
            path.display(),
            err.error
        ))
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use db_core::{DbKind, SslConfig};
    use tempfile::TempDir;

    fn profile(name: &str) -> ConnectionProfile {
        ConnectionProfile {
            id: Uuid::new_v4(),
            name: name.into(),
            kind: DbKind::Postgres,
            host: "localhost".into(),
            port: 5432,
            database: "postgres".into(),
            username: "postgres".into(),
            ssl: SslConfig::default(),
            read_only: true,
            statement_timeout_ms: 30_000,
            connect_timeout_ms: 10_000,
            tab_label: None,
            tab_color: None,
            ssh_tunnel: None,
        }
    }

    #[test]
    fn missing_file_is_empty_list() {
        let dir = TempDir::new().unwrap();
        let store = ProfileStore::load(dir.path().join("profiles.json")).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(!dir.path().join("profiles.json").exists());
    }

    #[test]
    fn upsert_list_update_remove_round_trip() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("profiles.json");
        let store = ProfileStore::load(&path).unwrap();

        let a = profile("alpha");
        let b = profile("beta");
        store.upsert(a.clone()).unwrap();
        store.upsert(b.clone()).unwrap();

        assert_eq!(store.list().unwrap(), vec![a.clone(), b.clone()]);
        assert_eq!(store.get(a.id).unwrap(), Some(a.clone()));
        assert!(store.get(Uuid::new_v4()).unwrap().is_none());

        // Update in place keeps order.
        let mut updated = a.clone();
        updated.name = "alpha-renamed".into();
        store.upsert(updated.clone()).unwrap();
        assert_eq!(store.list().unwrap(), vec![updated.clone(), b.clone()]);

        // On-disk file shape.
        let raw = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["version"], 1);
        assert_eq!(parsed["profiles"].as_array().unwrap().len(), 2);
        assert!(!raw.contains("password"));

        // Reload from disk sees the same data.
        let reloaded = ProfileStore::load(&path).unwrap();
        assert_eq!(reloaded.list().unwrap(), vec![updated.clone(), b.clone()]);

        // Remove.
        let updated_id = updated.id;
        let removed = store.remove(updated_id).unwrap();
        assert_eq!(removed, Some(updated));
        assert!(store.remove(updated_id).unwrap().is_none());
        assert_eq!(store.list().unwrap(), vec![b.clone()]);

        let raw = fs::read_to_string(&path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["profiles"].as_array().unwrap().len(), 1);
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "profiles.json")
            .collect();
        assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
    }

    #[test]
    fn corrupt_file_is_backed_up_and_store_starts_empty() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("profiles.json");
        fs::write(&path, b"{ definitely not json").unwrap();

        let store = ProfileStore::load(&path).unwrap();
        assert!(store.list().unwrap().is_empty());
        // Original was moved aside, not overwritten.
        assert!(!path.exists());

        let backups: Vec<PathBuf> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().starts_with("profiles.json.corrupt-"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            fs::read_to_string(&backups[0]).unwrap(),
            "{ definitely not json"
        );

        // Saving afterwards creates a fresh valid file.
        let p = profile("fresh");
        store.upsert(p.clone()).unwrap();
        let reloaded = ProfileStore::load(&path).unwrap();
        assert_eq!(reloaded.list().unwrap(), vec![p]);
    }

    #[test]
    fn unknown_tab_color_keeps_the_profile() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("profiles.json");
        let content = r#"{
            "version": 1,
            "profiles": [{
                "id": "00000000-0000-4000-8000-000000000000",
                "name": "local",
                "tabColor": "teal",
                "kind": "postgres",
                "host": "localhost",
                "port": 5432,
                "database": "postgres",
                "username": "postgres"
            }]
        }"#;
        fs::write(&path, content).unwrap();

        let profiles = ProfileStore::load(&path).unwrap().list().unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "local");
        assert_eq!(profiles[0].tab_color, None);
        let corrupt = fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("profiles.json.corrupt-")
        });
        assert!(!corrupt);
    }

    #[test]
    fn unknown_version_is_treated_as_corrupt() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("profiles.json");
        fs::write(&path, br#"{ "version": 99, "profiles": [] }"#).unwrap();

        let store = ProfileStore::load(&path).unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(!path.exists());
        assert!(fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("profiles.json.corrupt-")
        }));
    }

    #[test]
    fn creates_missing_parent_directories_on_save() {
        let dir = TempDir::new().unwrap();
        let path = dir
            .path()
            .join("nested")
            .join("config")
            .join("profiles.json");
        let store = ProfileStore::load(&path).unwrap();
        let p = profile("nested");
        store.upsert(p.clone()).unwrap();
        assert!(path.exists());
        assert_eq!(ProfileStore::load(&path).unwrap().list().unwrap(), vec![p]);
    }
}
