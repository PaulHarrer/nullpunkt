//! Secret storage abstraction for profile credentials.
//!
//! Passwords are never part of a [`crate::ConnectionProfile`]. The desktop app
//! stores them in the operating system keyring through [`KeyringStore`]
//! (feature `keyring`); tests use [`MemorySecretStore`].
//!
//! Each profile has two independent secret slots:
//! * the database password ([`SecretStore::get`] / [`SecretStore::set`] /
//!   [`SecretStore::delete`]);
//! * the SSH tunnel secret — an SSH password or private-key passphrase
//!   ([`SecretStore::get_ssh`] / [`SecretStore::set_ssh`] /
//!   [`SecretStore::delete_ssh`]).
//!
//! Security notes:
//! * Secrets only travel as [`secrecy::SecretString`].
//! * Error messages never include the secret value or any part of it.
//! * `delete` of a missing entry is a no-op (`Ok(())`).

use std::collections::HashMap;
use std::sync::Mutex;

use secrecy::{ExposeSecret, SecretString};
use uuid::Uuid;

use crate::error::DbError;

/// Persistent or in-memory storage for per-profile secrets, keyed by profile id.
pub trait SecretStore: Send + Sync {
    /// Fetch the stored database password; `Ok(None)` when no entry exists.
    fn get(&self, profile_id: Uuid) -> Result<Option<SecretString>, DbError>;

    /// Store (or replace) the database password for `profile_id`.
    fn set(&self, profile_id: Uuid, secret: &SecretString) -> Result<(), DbError>;

    /// Delete the database password for `profile_id`. Deleting a missing
    /// entry is `Ok(())`.
    fn delete(&self, profile_id: Uuid) -> Result<(), DbError>;

    /// Fetch the stored SSH password or key passphrase; `Ok(None)` when absent.
    fn get_ssh(&self, profile_id: Uuid) -> Result<Option<SecretString>, DbError>;

    /// Store (or replace) the SSH password or key passphrase for `profile_id`.
    fn set_ssh(&self, profile_id: Uuid, secret: &SecretString) -> Result<(), DbError>;

    /// Delete the SSH secret for `profile_id`. Deleting a missing entry is
    /// `Ok(())`.
    fn delete_ssh(&self, profile_id: Uuid) -> Result<(), DbError>;
}

/// In-memory [`SecretStore`] for tests and non-persistent sessions.
///
/// The maps are guarded by `Mutex`es and values are [`SecretString`]s, so they
/// are zeroized on drop and never rendered by `Debug`.
#[derive(Default)]
pub struct MemorySecretStore {
    entries: Mutex<HashMap<Uuid, SecretString>>,
    ssh_entries: Mutex<HashMap<Uuid, SecretString>>,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(
        mutex: &Mutex<HashMap<Uuid, SecretString>>,
    ) -> Result<std::sync::MutexGuard<'_, HashMap<Uuid, SecretString>>, DbError> {
        mutex
            .lock()
            .map_err(|_| DbError::Internal("secret store lock poisoned".into()))
    }

    fn get_from(
        mutex: &Mutex<HashMap<Uuid, SecretString>>,
        profile_id: Uuid,
    ) -> Result<Option<SecretString>, DbError> {
        let guard = Self::lock(mutex)?;
        Ok(guard
            .get(&profile_id)
            .map(|secret| SecretString::from(secret.expose_secret().to_owned())))
    }

    fn set_in(
        mutex: &Mutex<HashMap<Uuid, SecretString>>,
        profile_id: Uuid,
        secret: &SecretString,
    ) -> Result<(), DbError> {
        let mut guard = Self::lock(mutex)?;
        guard.insert(
            profile_id,
            SecretString::from(secret.expose_secret().to_owned()),
        );
        Ok(())
    }

    fn delete_from(
        mutex: &Mutex<HashMap<Uuid, SecretString>>,
        profile_id: Uuid,
    ) -> Result<(), DbError> {
        let mut guard = Self::lock(mutex)?;
        guard.remove(&profile_id);
        Ok(())
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, profile_id: Uuid) -> Result<Option<SecretString>, DbError> {
        Self::get_from(&self.entries, profile_id)
    }

    fn set(&self, profile_id: Uuid, secret: &SecretString) -> Result<(), DbError> {
        Self::set_in(&self.entries, profile_id, secret)
    }

    fn delete(&self, profile_id: Uuid) -> Result<(), DbError> {
        Self::delete_from(&self.entries, profile_id)
    }

    fn get_ssh(&self, profile_id: Uuid) -> Result<Option<SecretString>, DbError> {
        Self::get_from(&self.ssh_entries, profile_id)
    }

    fn set_ssh(&self, profile_id: Uuid, secret: &SecretString) -> Result<(), DbError> {
        Self::set_in(&self.ssh_entries, profile_id, secret)
    }

    fn delete_ssh(&self, profile_id: Uuid) -> Result<(), DbError> {
        Self::delete_from(&self.ssh_entries, profile_id)
    }
}

#[cfg(feature = "keyring")]
mod keyring_store {
    use keyring::Error as KeyringError;
    use secrecy::{ExposeSecret, SecretString};
    use uuid::Uuid;

    use super::SecretStore;
    use crate::error::DbError;

    /// [`SecretStore`] backed by the operating system credential store.
    ///
    /// Service name is [`KeyringStore::SERVICE`]; the account name is the
    /// profile UUID string. On Windows this uses the Windows Credential
    /// Manager (`windows-native`), on macOS/iOS the Keychain (`apple-native`)
    /// and on Linux the kernel keyring plus Secret Service
    /// (`linux-native-sync-persistent` with `crypto-rust`, never OpenSSL).
    ///
    /// Errors are mapped to [`DbError::Internal`] with a message that describes
    /// the failure kind only. The secret value is never formatted into an
    /// error or log message.
    #[derive(Debug, Clone)]
    pub struct KeyringStore {
        service: String,
    }

    impl Default for KeyringStore {
        fn default() -> Self {
            Self::new()
        }
    }

    impl KeyringStore {
        /// Keyring service name under which all Nullpunkt entries live.
        pub const SERVICE: &'static str = "app.nullpunkt.client";

        pub fn new() -> Self {
            Self {
                service: Self::SERVICE.to_string(),
            }
        }

        fn entry(&self, profile_id: Uuid) -> Result<keyring::Entry, DbError> {
            self.named_entry(profile_id, "")
        }

        /// SSH secrets live under `"<uuid>:ssh"`, separate from the database
        /// password at `"<uuid>"` so existing saved passwords keep working.
        fn ssh_entry(&self, profile_id: Uuid) -> Result<keyring::Entry, DbError> {
            self.named_entry(profile_id, ":ssh")
        }

        fn named_entry(&self, profile_id: Uuid, suffix: &str) -> Result<keyring::Entry, DbError> {
            let account = format!("{profile_id}{suffix}");
            keyring::Entry::new(&self.service, &account).map_err(map_error("open"))
        }
    }

    /// Map a `keyring` error into a [`DbError`] without touching the secret.
    ///
    /// `NoEntry` is handled by the callers where it means "absent"; anything
    /// else becomes a sanitized internal error carrying only the platform
    /// error's own `Display` (which never contains a password we passed in).
    fn map_error(action: &'static str) -> impl Fn(KeyringError) -> DbError {
        move |err| match err {
            KeyringError::NoEntry => DbError::Internal(format!("keyring {action}: no entry")),
            other => DbError::Internal(format!("keyring {action} failed: {other}")),
        }
    }

    impl SecretStore for KeyringStore {
        fn get(&self, profile_id: Uuid) -> Result<Option<SecretString>, DbError> {
            let entry = self.entry(profile_id)?;
            match entry.get_password() {
                Ok(password) => Ok(Some(SecretString::from(password))),
                Err(KeyringError::NoEntry) => Ok(None),
                Err(other) => Err(map_error("get")(other)),
            }
        }

        fn set(&self, profile_id: Uuid, secret: &SecretString) -> Result<(), DbError> {
            let entry = self.entry(profile_id)?;
            entry
                .set_password(secret.expose_secret())
                .map_err(map_error("set"))
        }

        fn delete(&self, profile_id: Uuid) -> Result<(), DbError> {
            let entry = self.entry(profile_id)?;
            match entry.delete_credential() {
                Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
                Err(other) => Err(map_error("delete")(other)),
            }
        }

        fn get_ssh(&self, profile_id: Uuid) -> Result<Option<SecretString>, DbError> {
            let entry = self.ssh_entry(profile_id)?;
            match entry.get_password() {
                Ok(password) => Ok(Some(SecretString::from(password))),
                Err(KeyringError::NoEntry) => Ok(None),
                Err(other) => Err(map_error("get ssh")(other)),
            }
        }

        fn set_ssh(&self, profile_id: Uuid, secret: &SecretString) -> Result<(), DbError> {
            let entry = self.ssh_entry(profile_id)?;
            entry
                .set_password(secret.expose_secret())
                .map_err(map_error("set ssh"))
        }

        fn delete_ssh(&self, profile_id: Uuid) -> Result<(), DbError> {
            let entry = self.ssh_entry(profile_id)?;
            match entry.delete_credential() {
                Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
                Err(other) => Err(map_error("delete ssh")(other)),
            }
        }
    }
}

#[cfg(feature = "keyring")]
pub use keyring_store::KeyringStore;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_round_trip_and_overwrite() {
        let store = MemorySecretStore::new();
        let id = Uuid::new_v4();

        assert!(store.get(id).unwrap().is_none());

        let first = SecretString::from("first-secret".to_string());
        store.set(id, &first).unwrap();
        let got = store.get(id).unwrap().unwrap();
        assert_eq!(got.expose_secret(), "first-secret");

        let second = SecretString::from("second-secret".to_string());
        store.set(id, &second).unwrap();
        let got = store.get(id).unwrap().unwrap();
        assert_eq!(got.expose_secret(), "second-secret");
    }

    #[test]
    fn memory_store_delete_is_idempotent_and_scoped_by_id() {
        let store = MemorySecretStore::new();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();

        store
            .set(a, &SecretString::from("secret-a".to_string()))
            .unwrap();
        store
            .set(b, &SecretString::from("secret-b".to_string()))
            .unwrap();

        // Deleting a never-stored id is fine.
        store.delete(Uuid::new_v4()).unwrap();

        store.delete(a).unwrap();
        store.delete(a).unwrap();
        assert!(store.get(a).unwrap().is_none());

        // Deleting `a` did not affect `b`.
        assert_eq!(store.get(b).unwrap().unwrap().expose_secret(), "secret-b");
    }

    #[test]
    fn memory_store_keeps_db_and_ssh_secrets_separate() {
        let store = MemorySecretStore::new();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();

        let db = SecretString::from("db-password".to_string());
        let ssh = SecretString::from("ssh-passphrase".to_string());
        store.set(a, &db).unwrap();
        store.set_ssh(a, &ssh).unwrap();
        store.set(b, &db).unwrap();

        assert_eq!(
            store.get(a).unwrap().unwrap().expose_secret(),
            "db-password"
        );
        assert_eq!(
            store.get_ssh(a).unwrap().unwrap().expose_secret(),
            "ssh-passphrase"
        );
        assert_eq!(
            store.get(b).unwrap().unwrap().expose_secret(),
            "db-password"
        );
        assert!(store.get_ssh(b).unwrap().is_none());

        // Deleting one slot does not touch the other.
        store.delete(a).unwrap();
        assert!(store.get(a).unwrap().is_none());
        assert_eq!(
            store.get_ssh(a).unwrap().unwrap().expose_secret(),
            "ssh-passphrase"
        );
        store.delete_ssh(a).unwrap();
        store.delete_ssh(a).unwrap();
        assert!(store.get_ssh(a).unwrap().is_none());
        assert_eq!(
            store.get(b).unwrap().unwrap().expose_secret(),
            "db-password"
        );
    }

    #[cfg(feature = "keyring")]
    #[test]
    #[ignore = "requires a real OS keyring (Windows Credential Manager / Keychain / Secret Service)"]
    fn keyring_round_trip() {
        let store = KeyringStore::new();
        let id = Uuid::new_v4();
        let secret = SecretString::from(format!("nullpunkt-roundtrip-{id}"));

        // Start clean even if a previous run died midway.
        store.delete(id).unwrap();
        assert!(store.get(id).unwrap().is_none());

        store.set(id, &secret).unwrap();
        let fetched = store.get(id).unwrap().expect("entry was just stored");
        assert_eq!(fetched.expose_secret(), secret.expose_secret());

        // Overwrite works as well.
        let replacement = SecretString::from(format!("nullpunkt-replacement-{id}"));
        store.set(id, &replacement).unwrap();
        assert_eq!(
            store.get(id).unwrap().unwrap().expose_secret(),
            replacement.expose_secret()
        );

        store.delete(id).unwrap();
        assert!(store.get(id).unwrap().is_none());
        // Deleting a missing entry is still Ok.
        store.delete(id).unwrap();
    }
}
