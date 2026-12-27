//! App-owned Trust-On-First-Use known-hosts store.
//!
//! Format: one line per endpoint in an OpenSSH-like text format
//!
//! ```text
//! [host]:port keytype base64
//! ```
//!
//! The port is always written (IPv6 hosts are bracketed: `[::1]:2222`).
//! Blank lines and `#` comments are ignored. One host key is recorded per
//! `(host, port)` endpoint: the first key seen is trusted, a later
//! presentation of a different key is rejected with
//! [`DbError::SshHostKeyMismatch`].
//!
//! Writes use a temporary file in the same directory followed by a rename so
//! readers never observe a partially written file.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use russh::keys::{HashAlg, PublicKey};

use crate::error::DbError;

/// Result of checking a server host key against the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnownHostStatus {
    /// The presented key matched the recorded key for this endpoint.
    Known,
    /// No key was recorded for this endpoint; the presented key was stored.
    NewlyTrusted,
}

type Endpoint = (String, u16);

#[derive(Clone)]
struct StoredKey(PublicKey);

struct Inner {
    path: Option<PathBuf>,
    entries: Mutex<BTreeMap<Endpoint, StoredKey>>,
}

/// Persistent (file-backed) or in-memory known-hosts store.
///
/// Cheap to clone: clones share the same underlying map and file path.
#[derive(Clone)]
pub struct KnownHostsStore {
    inner: Arc<Inner>,
}

impl fmt::Debug for KnownHostsStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KnownHostsStore")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

impl KnownHostsStore {
    /// In-memory store for tests; keys are not persisted anywhere.
    pub fn in_memory() -> Self {
        Self {
            inner: Arc::new(Inner {
                path: None,
                entries: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    /// Open (or create on first write) a file-backed known-hosts store.
    ///
    /// A missing file is an empty store; a malformed existing file is a
    /// [`DbError::Config`] error so corruption or tampering is not silently
    /// ignored.
    pub fn file(path: impl Into<PathBuf>) -> Result<Self, DbError> {
        let path = path.into();
        let entries = load_file(&path)?;
        Ok(Self {
            inner: Arc::new(Inner {
                path: Some(path),
                entries: Mutex::new(entries),
            }),
        })
    }

    /// File path backing this store, if any.
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    /// Check a presented server host key for `host:port`.
    ///
    /// * Unknown endpoint: record the key (atomically persisted when
    ///   file-backed) and return [`KnownHostStatus::NewlyTrusted`].
    /// * Matching key: return [`KnownHostStatus::Known`].
    /// * Different key: return [`DbError::SshHostKeyMismatch`] containing the
    ///   expected and actual `SHA256:` fingerprints.
    pub fn check_and_record(
        &self,
        host: &str,
        port: u16,
        key: &PublicKey,
    ) -> Result<KnownHostStatus, DbError> {
        let endpoint = endpoint_key(host, port);
        let mut entries = self.lock()?;
        if let Some(recorded) = entries.get(&endpoint) {
            if recorded.0.key_data() == key.key_data() {
                return Ok(KnownHostStatus::Known);
            }
            return Err(DbError::SshHostKeyMismatch {
                host: endpoint.0,
                port: endpoint.1,
                expected: sha256_fingerprint(&recorded.0),
                actual: sha256_fingerprint(key),
            });
        }

        let mut normalized = key.clone();
        normalized.set_comment("");
        let mut candidate = entries.clone();
        candidate.insert(endpoint, StoredKey(normalized));
        self.persist(&candidate)?;
        *entries = candidate;
        Ok(KnownHostStatus::NewlyTrusted)
    }

    /// Forget the recorded host key for `host:port`. Returns `true` when an
    /// entry existed and was removed.
    pub fn remove(&self, host: &str, port: u16) -> Result<bool, DbError> {
        let endpoint = endpoint_key(host, port);
        let mut entries = self.lock()?;
        if !entries.contains_key(&endpoint) {
            return Ok(false);
        }
        let mut candidate = entries.clone();
        candidate.remove(&endpoint);
        self.persist(&candidate)?;
        *entries = candidate;
        Ok(true)
    }

    fn lock(&self) -> Result<MutexGuard<'_, BTreeMap<Endpoint, StoredKey>>, DbError> {
        self.inner
            .entries
            .lock()
            .map_err(|_| DbError::Internal("known hosts store lock poisoned".into()))
    }

    fn persist(&self, entries: &BTreeMap<Endpoint, StoredKey>) -> Result<(), DbError> {
        let Some(path) = &self.inner.path else {
            return Ok(());
        };
        let mut contents = String::new();
        for ((host, port), key) in entries {
            let openssh = key
                .0
                .to_openssh()
                .map_err(|err| DbError::Internal(format!("cannot encode SSH host key: {err}")))?;
            contents.push_str(&format_endpoint(host, *port));
            contents.push(' ');
            contents.push_str(&openssh);
            contents.push('\n');
        }
        write_atomic(path, contents.as_bytes())
    }
}

fn sha256_fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

fn endpoint_key(host: &str, port: u16) -> Endpoint {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(trimmed);
    (unbracketed.to_ascii_lowercase(), port)
}

fn format_endpoint(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn parse_endpoint(text: &str) -> Option<Endpoint> {
    let (host, port_str) = if let Some(rest) = text.strip_prefix('[') {
        rest.split_once("]:")?
    } else {
        let (host, port_str) = text.rsplit_once(':')?;
        if host.contains(':') {
            return None;
        }
        (host, port_str)
    };
    let port: u16 = port_str.parse().ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

fn load_file(path: &Path) -> Result<BTreeMap<Endpoint, StoredKey>, DbError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => {
            return Err(DbError::Io(format!(
                "cannot read known hosts file `{}`: {err}",
                path.display()
            )));
        }
    };

    let mut entries = BTreeMap::new();
    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (endpoint_text, key_text) = line
            .split_once(char::is_whitespace)
            .ok_or_else(|| invalid_line(path, line_number, "expected `<host>:<port> <key>`"))?;
        let endpoint = parse_endpoint(endpoint_text)
            .ok_or_else(|| invalid_line(path, line_number, "invalid `<host>:<port>` endpoint"))?;
        let mut key = PublicKey::from_openssh(key_text.trim()).map_err(|err| {
            invalid_line(path, line_number, &format!("invalid SSH public key: {err}"))
        })?;
        key.set_comment("");
        entries.insert(endpoint, StoredKey(key));
    }
    Ok(entries)
}

fn invalid_line(path: &Path, line_number: usize, detail: &str) -> DbError {
    DbError::Config(format!(
        "invalid known hosts file `{}` at line {line_number}: {detail}",
        path.display()
    ))
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<(), DbError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| {
        DbError::Io(format!(
            "cannot create directory `{}` for known hosts file: {err}",
            parent.display()
        ))
    })?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("known_hosts");
    let temp_path = parent.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(DbError::Io(format!(
            "cannot write known hosts file `{}`: {err}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Two fixed ed25519 public keys (from russh's own test fixtures).
    const KEY_A: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const KEY_B: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G2sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";

    fn key_a() -> PublicKey {
        PublicKey::from_openssh(KEY_A).unwrap()
    }

    fn key_b() -> PublicKey {
        PublicKey::from_openssh(KEY_B).unwrap()
    }

    fn temp_store_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        (dir, path)
    }

    #[test]
    fn tofu_new_match_mismatch_remove() {
        let store = KnownHostsStore::in_memory();
        assert_eq!(
            store
                .check_and_record("jump.example", 22, &key_a())
                .unwrap(),
            KnownHostStatus::NewlyTrusted
        );
        assert_eq!(
            store
                .check_and_record("jump.example", 22, &key_a())
                .unwrap(),
            KnownHostStatus::Known
        );

        let err = store
            .check_and_record("jump.example", 22, &key_b())
            .unwrap_err();
        match err {
            DbError::SshHostKeyMismatch {
                host,
                port,
                expected,
                actual,
            } => {
                assert_eq!(host, "jump.example");
                assert_eq!(port, 22);
                assert_eq!(expected, sha256_fingerprint(&key_a()));
                assert_eq!(actual, sha256_fingerprint(&key_b()));
                assert!(expected.starts_with("SHA256:"));
                assert!(actual.starts_with("SHA256:"));
                assert_ne!(expected, actual);
            }
            other => panic!("expected SshHostKeyMismatch, got {other:?}"),
        }

        // Same host on a different port is a separate endpoint.
        assert_eq!(
            store
                .check_and_record("jump.example", 2222, &key_b())
                .unwrap(),
            KnownHostStatus::NewlyTrusted
        );

        assert!(store.remove("jump.example", 22).unwrap());
        assert!(!store.remove("jump.example", 22).unwrap());
        // After forgetting, TOFU accepts the new key.
        assert_eq!(
            store
                .check_and_record("jump.example", 22, &key_b())
                .unwrap(),
            KnownHostStatus::NewlyTrusted
        );
    }

    #[test]
    fn host_comparison_is_case_insensitive() {
        let store = KnownHostsStore::in_memory();
        assert_eq!(
            store
                .check_and_record("Jump.Example", 22, &key_a())
                .unwrap(),
            KnownHostStatus::NewlyTrusted
        );
        assert_eq!(
            store
                .check_and_record("jump.example", 22, &key_a())
                .unwrap(),
            KnownHostStatus::Known
        );
    }

    #[test]
    fn file_store_persists_and_round_trips() {
        let (_dir, path) = temp_store_path();
        {
            let store = KnownHostsStore::file(&path).unwrap();
            assert_eq!(store.path(), Some(path.as_path()));
            store
                .check_and_record("jump.example", 2222, &key_a())
                .unwrap();
            store.check_and_record("[::1]", 22, &key_b()).unwrap();
        }

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("jump.example:2222 ssh-ed25519 "));
        assert!(text.contains("[::1]:22 ssh-ed25519 "));

        let reopened = KnownHostsStore::file(&path).unwrap();
        assert_eq!(
            reopened
                .check_and_record("jump.example", 2222, &key_a())
                .unwrap(),
            KnownHostStatus::Known
        );
        assert_eq!(
            reopened.check_and_record("::1", 22, &key_b()).unwrap(),
            KnownHostStatus::Known
        );
        assert!(matches!(
            reopened.check_and_record("jump.example", 2222, &key_b()),
            Err(DbError::SshHostKeyMismatch { .. })
        ));

        assert!(reopened.remove("jump.example", 2222).unwrap());
        let reopened_again = KnownHostsStore::file(&path).unwrap();
        assert_eq!(
            reopened_again
                .check_and_record("::1", 22, &key_b())
                .unwrap(),
            KnownHostStatus::Known
        );
        assert_eq!(
            reopened_again
                .check_and_record("jump.example", 2222, &key_b())
                .unwrap(),
            KnownHostStatus::NewlyTrusted
        );
    }

    #[test]
    fn file_store_creates_missing_parent_directory_and_ignores_comments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("known_hosts");
        let store = KnownHostsStore::file(&path).unwrap();
        store
            .check_and_record("jump.example", 22, &key_a())
            .unwrap();
        assert!(path.exists());

        let with_comments = format!(
            "# comment\n\n  \n{}\n",
            std::fs::read_to_string(&path).unwrap().trim()
        );
        std::fs::write(&path, with_comments).unwrap();
        let reopened = KnownHostsStore::file(&path).unwrap();
        assert_eq!(
            reopened
                .check_and_record("jump.example", 22, &key_a())
                .unwrap(),
            KnownHostStatus::Known
        );
    }

    #[test]
    fn malformed_file_is_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        for bad in [
            "not-an-endpoint ssh-ed25519 AAAA\n",
            "host:notaport ssh-ed25519 AAAA\n",
            "host:22 ssh-ed25519 !!!not-base64!!!\n",
            "host:22\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(
                matches!(KnownHostsStore::file(&path), Err(DbError::Config(_))),
                "{bad:?}"
            );
        }
    }
}
